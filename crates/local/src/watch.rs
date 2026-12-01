//! Optional folder watcher: rescans the library by itself when files come and go.
//!
//! One background thread owns the `notify` watcher, a debounce timer and the rescans. Events
//! only mark the library as "dirty"; a rescan starts when the folders have been quiet for
//! [`WatchOptions::quiet`] (or after [`WatchOptions::max_wait`] of constant changes), so a
//! whole album copied into a folder is one rescan, not one per file. The rescan is the usual
//! incremental one ([`LocalLibrary::rescan`]), so it only reads what changed.
//!
//! Things that go wrong are handled without touching the index:
//!
//! * A root that disappears (an unplugged drive) is unwatched. Rescans keep its songs, because
//!   the scanner treats an unreadable root as "unknown", not "empty". It is polled every
//!   [`WatchOptions::root_check`] and watched again, with a rescan, when it comes back.
//! * If the system refuses more watches (inotify limits, the FSEvents stream limit), the watcher
//!   stops for good and says so with [`WatchEvent::Stopped`]; the library keeps working with
//!   manual rescans.
//! * A rescan that finds another scan running (the app's own) is retried after the quiet period.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecursiveMode, Watcher};

use crate::error::LocalError;
use crate::library::{LocalLibrary, covers_dir};
use crate::probe;
use crate::scan::{ScanReport, clean_root};

/// Timing of a [`LibraryWatcher`].
#[derive(Clone, Copy, Debug)]
pub struct WatchOptions {
    /// How long the folders must be quiet before a rescan starts.
    pub quiet: Duration,
    /// The longest a rescan is postponed while changes keep coming (a very long copy).
    pub max_wait: Duration,
    /// How often the roots are checked for having disappeared, come back or been reconfigured.
    pub root_check: Duration,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self { quiet: Duration::from_millis(1500), max_wait: Duration::from_secs(30), root_check: Duration::from_secs(5) }
    }
}

/// What the watcher tells its owner. Sent from the watcher's thread: do not block in the callback
/// and do not drop the [`LibraryWatcher`] from inside it.
#[derive(Clone, Debug)]
pub enum WatchEvent {
    /// A rescan caused by changes in the folders finished. The catalog is already updated.
    /// `report.cancelled` is never set here: a cancelled rescan means the watcher is stopping.
    Rescanned(ScanReport),
    /// Watching stopped for good and the library only updates on manual rescans. The text is
    /// Spanish and fit to show to the user.
    Stopped(String),
}

/// Keeps a library's folders watched while it is alive. Dropping it stops the watcher, cancels a
/// rescan in progress and waits for the thread to end. Made by [`LocalLibrary::watch`].
pub struct LibraryWatcher {
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    wake: Sender<Message>,
    thread: Option<JoinHandle<()>>,
}

impl LibraryWatcher {
    /// `false` once watching stopped by itself (see [`WatchEvent::Stopped`]).
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }
}

impl Drop for LibraryWatcher {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.wake.send(Message::Stop);
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

impl LocalLibrary {
    /// Watches the configured folders and rescans in the background when audio files or folders
    /// are added, removed, renamed or changed, with the default [`WatchOptions`]. Roots that are
    /// added or removed with [`set_roots`](Self::set_roots) are picked up within
    /// [`WatchOptions::root_check`]; they are not rescanned by the watcher (the caller does that).
    ///
    /// It does not scan when it starts: call [`rescan`](Self::rescan) as usual. `on_event` runs on
    /// the watcher's thread.
    pub fn watch(self: &Arc<Self>, on_event: impl FnMut(WatchEvent) + Send + 'static) -> LibraryWatcher {
        self.watch_with(WatchOptions::default(), on_event)
    }

    /// Like [`watch`](Self::watch) with explicit timing.
    pub fn watch_with(
        self: &Arc<Self>,
        options: WatchOptions,
        on_event: impl FnMut(WatchEvent) + Send + 'static,
    ) -> LibraryWatcher {
        let cancel = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(true));
        let (wake, inbox) = mpsc::channel();
        let worker = Worker {
            library: Arc::clone(self),
            options,
            cancel: Arc::clone(&cancel),
            active: Arc::clone(&active),
            wake: wake.clone(),
            inbox,
            on_event: Box::new(on_event),
        };
        let spawned = thread::Builder::new().name("local-library-watch".into()).spawn(move || worker.run());
        let thread = match spawned {
            Ok(handle) => Some(handle),
            Err(error) => {
                log::warn!("local watch: cannot start the thread: {error}");
                active.store(false, Ordering::Relaxed);
                None
            }
        };
        LibraryWatcher { cancel, active, wake, thread }
    }
}

enum Message {
    Fs(notify::Result<Event>),
    Stop,
}

/// One configured root as the watcher sees it.
struct RootWatch {
    /// As the scanner sees it (absolute, cleaned).
    clean: PathBuf,
    /// With links resolved: what is handed to the OS, and the form FSEvents reports back.
    real: PathBuf,
    watching: bool,
    /// It was unreadable when last looked at, so when it is back it needs a rescan.
    was_missing: bool,
    warned: bool,
}

/// Paths the library writes itself while scanning; their events must not cause more scans.
struct Ignored {
    covers_dir: PathBuf,
    index_dir: PathBuf,
    index_stem: String,
}

struct Worker {
    library: Arc<LocalLibrary>,
    options: WatchOptions,
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    wake: Sender<Message>,
    inbox: mpsc::Receiver<Message>,
    on_event: Box<dyn FnMut(WatchEvent) + Send>,
}

/// Sets `active` to false however the thread ends.
struct ActiveGuard(Arc<AtomicBool>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// When the pending changes are due for a rescan.
#[derive(Clone, Copy)]
struct Pending {
    first: Instant,
    last: Instant,
}

impl Worker {
    fn run(mut self) {
        let _guard = ActiveGuard(Arc::clone(&self.active));
        let sender = self.wake.clone();
        let mut watcher = match notify::recommended_watcher(move |result| {
            let _ = sender.send(Message::Fs(result));
        }) {
            Ok(watcher) => watcher,
            Err(error) => {
                log::warn!("local watch: the watcher could not start: {error}");
                (self.on_event)(WatchEvent::Stopped(
                    "No se pudieron vigilar las carpetas. Usa «Actualizar biblioteca» para ver los cambios".into(),
                ));
                return;
            }
        };
        let ignored = self.ignored();
        let mut roots: Vec<RootWatch> = Vec::new();
        if let Err(reason) = self.sync_roots(&mut watcher, &mut roots) {
            (self.on_event)(WatchEvent::Stopped(reason));
            return;
        }

        let mut pending: Option<Pending> = None;
        let mut next_root_check = Instant::now() + self.options.root_check;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return;
            }
            let now = Instant::now();
            let mut wait = next_root_check.saturating_duration_since(now);
            if let Some(pending) = pending {
                wait = wait.min(self.due(pending).saturating_duration_since(now));
            }
            match self.inbox.recv_timeout(wait) {
                Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
                Ok(Message::Fs(Ok(event))) => {
                    self.forget_removed_roots(&mut watcher, &mut roots, &event);
                    if is_relevant(&event, &roots, &ignored) {
                        mark(&mut pending);
                    }
                }
                Ok(Message::Fs(Err(error))) => {
                    if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) {
                        log::warn!("local watch: the system limit of watches was reached");
                        (self.on_event)(WatchEvent::Stopped(LIMIT_MESSAGE.into()));
                        return;
                    }
                    // Unknown trouble (events lost, a folder that vanished): the safe answer is
                    // to look at the folders again.
                    log::debug!("local watch: error from the watcher: {error}");
                    mark(&mut pending);
                }
            }

            let now = Instant::now();
            if now >= next_root_check {
                next_root_check = now + self.options.root_check;
                match self.sync_roots(&mut watcher, &mut roots) {
                    Ok(true) => mark(&mut pending),
                    Ok(false) => {}
                    Err(reason) => {
                        (self.on_event)(WatchEvent::Stopped(reason));
                        return;
                    }
                }
            }

            if let Some(waiting) = pending
                && Instant::now() >= self.due(waiting)
            {
                pending = None;
                match self.library.rescan(&self.cancel, &mut |_| {}) {
                    Ok(report) if report.cancelled => return,
                    Ok(report) => (self.on_event)(WatchEvent::Rescanned(report)),
                    Err(LocalError::ScanInProgress) => {
                        // The app's own scan may have started before this change: look again
                        // when it is done.
                        mark(&mut pending);
                    }
                }
            }
        }
    }

    fn due(&self, pending: Pending) -> Instant {
        (pending.last + self.options.quiet).min(pending.first + self.options.max_wait)
    }

    fn ignored(&self) -> Ignored {
        let index_path = self.library.index_path();
        let index_dir = index_path.parent().map(Path::to_path_buf).unwrap_or_default();
        // Events carry resolved paths (FSEvents), so compare against the resolved folder.
        let index_dir = fs::canonicalize(&index_dir).unwrap_or(index_dir);
        let covers_name = covers_dir(index_path).file_name().map(PathBuf::from).unwrap_or_default();
        Ignored {
            covers_dir: index_dir.join(covers_name),
            index_stem: index_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            index_dir,
        }
    }

    /// Brings the watched roots in line with the configuration and the disk. `Ok(true)` when a
    /// root came back or vanished and so the library should be scanned; `Err` with the text for
    /// the user when the system cannot watch any more.
    fn sync_roots(&self, watcher: &mut notify::RecommendedWatcher, roots: &mut Vec<RootWatch>) -> Result<bool, String> {
        let mut configured: Vec<PathBuf> = Vec::new();
        for root in self.library.roots() {
            let root = clean_root(&root);
            if !configured.contains(&root) {
                configured.push(root);
            }
        }
        roots.retain(|root| {
            let keep = configured.contains(&root.clean);
            if !keep && root.watching {
                let _ = watcher.unwatch(&root.real);
            }
            keep
        });
        for clean in &configured {
            if !roots.iter().any(|root| root.clean == *clean) {
                roots.push(RootWatch {
                    clean: clean.clone(),
                    real: clean.clone(),
                    watching: false,
                    was_missing: false,
                    warned: false,
                });
            }
        }

        let mut rescan = false;
        for root in roots.iter_mut() {
            let readable = fs::read_dir(&root.clean).is_ok();
            if root.watching && !readable {
                log::info!("local watch: {} is not readable; its songs are kept", root.clean.display());
                let _ = watcher.unwatch(&root.real);
                root.watching = false;
                root.was_missing = true;
                rescan = true;
            } else if !root.watching && !readable {
                root.was_missing = true;
            } else if !root.watching {
                root.real = fs::canonicalize(&root.clean).unwrap_or_else(|_| root.clean.clone());
                match watcher.watch(&root.real, RecursiveMode::Recursive) {
                    Ok(()) => {
                        root.watching = true;
                        root.warned = false;
                        if root.was_missing {
                            log::info!("local watch: {} is back", root.clean.display());
                            root.was_missing = false;
                            rescan = true;
                        }
                    }
                    Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
                        log::warn!("local watch: the system limit of watches was reached on {}", root.clean.display());
                        return Err(LIMIT_MESSAGE.into());
                    }
                    Err(error) => {
                        if !root.warned {
                            log::warn!("local watch: cannot watch {}: {error}", root.clean.display());
                            root.warned = true;
                        }
                        root.was_missing = true;
                    }
                }
            }
        }
        Ok(rescan)
    }

    /// A removed root loses its OS watch with it: forget it so the next check watches the new
    /// folder if one appears in its place.
    fn forget_removed_roots(&self, watcher: &mut notify::RecommendedWatcher, roots: &mut [RootWatch], event: &Event) {
        if !matches!(event.kind, EventKind::Remove(_)) {
            return;
        }
        for root in roots.iter_mut().filter(|root| root.watching) {
            if event.paths.iter().any(|path| *path == root.real || *path == root.clean) {
                let _ = watcher.unwatch(&root.real);
                root.watching = false;
                root.was_missing = true;
            }
        }
    }
}

const LIMIT_MESSAGE: &str = "Tu sistema llegó al límite de carpetas que puede vigilar. La biblioteca ya no se actualiza sola: usa «Actualizar biblioteca» para ver los cambios";

fn mark(pending: &mut Option<Pending>) {
    let now = Instant::now();
    match pending {
        Some(waiting) => waiting.last = now,
        None => *pending = Some(Pending { first: now, last: now }),
    }
}

/// Whether the event can change what a scan finds: an audio file or playlist, or a folder.
fn is_relevant(event: &Event, roots: &[RootWatch], ignored: &Ignored) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    if event.paths.is_empty() {
        // "Something changed, look again" (lost events) comes with no path.
        return true;
    }
    event.paths.iter().any(|path| path_matters(path, roots, ignored))
}

fn path_matters(path: &Path, roots: &[RootWatch], ignored: &Ignored) -> bool {
    if is_ignored(path, ignored) || is_hidden(path, roots) {
        return false;
    }
    let extension = path.extension().and_then(|e| e.to_str());
    let is_listed = |extension: &str| {
        probe::is_audio_extension(extension) || matches!(extension.to_ascii_lowercase().as_str(), "m3u" | "m3u8")
    };
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => true,
        Ok(metadata) if metadata.is_file() => extension.is_some_and(is_listed),
        // Gone (or a broken link): all that is left is the name. No extension, or one that is
        // only digits ("Vol. 2"), may be a folder.
        _ => extension.is_none_or(|e| is_listed(e) || e.trim().chars().all(|c| c.is_ascii_digit())),
    }
}

fn is_ignored(path: &Path, ignored: &Ignored) -> bool {
    if path.starts_with(&ignored.covers_dir) {
        return true;
    }
    // The index and its `.tmp` sibling.
    let same_dir = path.parent().is_some_and(|dir| dir == ignored.index_dir);
    same_dir && !ignored.index_stem.is_empty() && path.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&ignored.index_stem))
}

/// Whether a part of the path below its root is hidden (`.name`), as the scanner skips those.
fn is_hidden(path: &Path, roots: &[RootWatch]) -> bool {
    roots.iter().any(|root| {
        let below = path.strip_prefix(&root.real).or_else(|_| path.strip_prefix(&root.clean));
        below.is_ok_and(|rel| rel.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.')))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(real: &str) -> Vec<RootWatch> {
        vec![RootWatch {
            clean: real.into(),
            real: real.into(),
            watching: true,
            was_missing: false,
            warned: false,
        }]
    }

    fn ignored() -> Ignored {
        Ignored { covers_dir: "/state/index-covers".into(), index_dir: "/state".into(), index_stem: "index".into() }
    }

    #[test]
    fn deleted_paths_are_judged_by_their_names() {
        let roots = roots("/gone/music");
        let ignored = ignored();
        assert!(path_matters(Path::new("/gone/music/a/Song.FLAC"), &roots, &ignored));
        assert!(path_matters(Path::new("/gone/music/a/list.m3u8"), &roots, &ignored));
        assert!(path_matters(Path::new("/gone/music/Album"), &roots, &ignored), "may be a folder");
        assert!(path_matters(Path::new("/gone/music/Album Vol. 2"), &roots, &ignored), "may be a folder");
        assert!(!path_matters(Path::new("/gone/music/a/notes.txt"), &roots, &ignored));
        assert!(!path_matters(Path::new("/gone/music/a/cover.jpg"), &roots, &ignored));
    }

    #[test]
    fn hidden_parts_and_the_librarys_own_files_are_ignored() {
        let roots = roots("/gone/.music");
        let ignored = ignored();
        assert!(path_matters(Path::new("/gone/.music/a.mp3"), &roots, &ignored), "only parts below the root count");
        assert!(!path_matters(Path::new("/gone/.music/.hidden/a.mp3"), &roots, &ignored));
        assert!(!path_matters(Path::new("/gone/.music/.a.mp3"), &roots, &ignored));
        assert!(!path_matters(Path::new("/state/index-covers/abc.png"), &roots, &ignored));
        assert!(!path_matters(Path::new("/state/index.json.tmp"), &roots, &ignored));
    }

    #[test]
    fn access_events_do_not_count_but_path_less_ones_do() {
        let roots = roots("/gone/music");
        let ignored = ignored();
        let access = Event::new(EventKind::Access(notify::event::AccessKind::Any)).add_path("/gone/music/a.mp3".into());
        assert!(!is_relevant(&access, &roots, &ignored));
        assert!(is_relevant(&Event::new(EventKind::Other), &roots, &ignored));
    }

    #[test]
    fn a_rescan_that_finds_another_scan_running_is_retried_afterwards() {
        use std::sync::mpsc::channel;

        let dir = std::env::temp_dir().join(format!("play-local-watch-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let music = dir.join("music");
        fs::create_dir_all(&music).unwrap();
        let music = fs::canonicalize(&music).unwrap();
        let library = Arc::new(LocalLibrary::open(crate::LocalConfig::new(vec![music.clone()], dir.join("index.json"))));
        let (sender, events) = channel();
        let options = WatchOptions {
            quiet: Duration::from_millis(300),
            max_wait: Duration::from_secs(5),
            root_check: Duration::from_millis(200),
        };
        let watcher = library.watch_with(options, move |event| {
            let _ = sender.send(event);
        });
        // FSEvents may still deliver the creation of the folders above: let that settle.
        thread::sleep(Duration::from_millis(1500));
        while events.try_recv().is_ok() {}

        let busy = library.pretend_scanning();
        let song = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tagged.wav");
        fs::copy(song, music.join("a.wav")).unwrap();
        let early = events.recv_timeout(Duration::from_millis(1500));
        assert!(early.is_err(), "no rescan while another one runs, got {early:?}");
        drop(busy);

        match events.recv_timeout(Duration::from_secs(20)) {
            Ok(WatchEvent::Rescanned(report)) => assert_eq!(report.added, 1),
            other => panic!("expected the retried rescan, got {other:?}"),
        }
        assert_eq!(library.stats().tracks, 1);
        drop(watcher);
        let _ = fs::remove_dir_all(&dir);
    }
}
