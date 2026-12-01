//! The folder watcher, with real files in temporary folders. Timings are short; every wait has a
//! generous ceiling so a slow machine fails by timeout only when nothing arrives at all.

mod common;

use std::fs;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use common::{Song, TempDir, open, scan, write_song};
use play_local::{LibraryWatcher, LocalLibrary, ScanReport, WatchEvent, WatchOptions};

const QUIET: Duration = Duration::from_millis(600);
const CEILING: Duration = Duration::from_secs(30);

fn options() -> WatchOptions {
    WatchOptions { quiet: QUIET, max_wait: Duration::from_secs(10), root_check: Duration::from_millis(300) }
}

/// A scanned library over `music` with a watcher that reports into the returned channel.
fn watched(music: &TempDir, state: &TempDir) -> (Arc<LocalLibrary>, LibraryWatcher, Receiver<WatchEvent>) {
    let library = Arc::new(open(music.path(), state));
    scan(&library);
    let (sender, events) = channel();
    let watcher = library.watch_with(options(), move |event| {
        let _ = sender.send(event);
    });
    settle(&events);
    (library, watcher, events)
}

/// FSEvents can still report what happened just before the watcher started (the test's own
/// setup), and that makes a rescan with nothing in it: let it come and discard it.
fn settle(events: &Receiver<WatchEvent>) {
    std::thread::sleep(QUIET + Duration::from_millis(1500));
    while events.try_recv().is_ok() {}
}

fn next_rescan(events: &Receiver<WatchEvent>) -> ScanReport {
    match events.recv_timeout(CEILING) {
        Ok(WatchEvent::Rescanned(report)) => report,
        Ok(WatchEvent::Stopped(reason)) => panic!("the watcher stopped: {reason}"),
        Err(_) => panic!("no rescan arrived"),
    }
}

/// Consumes events until `done` holds after one of them.
fn wait_until(events: &Receiver<WatchEvent>, done: impl Fn() -> bool) {
    let deadline = Instant::now() + CEILING;
    while !done() {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(WatchEvent::Stopped(reason)) => panic!("the watcher stopped: {reason}"),
            Ok(WatchEvent::Rescanned(_)) => {}
            Err(_) => panic!("the library never reached the expected state"),
        }
    }
}

/// How many rescans arrive in `window`.
fn rescans_within(events: &Receiver<WatchEvent>, window: Duration) -> usize {
    let deadline = Instant::now() + window;
    let mut count = 0;
    while let Ok(event) = events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if matches!(event, WatchEvent::Rescanned(_)) {
            count += 1;
        }
    }
    count
}

fn song(title: &str) -> Song {
    Song::new(title).artist("Ana")
}

#[test]
fn a_burst_of_new_songs_makes_one_rescan_and_updates_the_catalog() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("Ana/00.wav"), &song("Cero"));
    let (library, _watcher, events) = watched(&music, &state);
    assert_eq!(library.stats().tracks, 1);

    for n in 1..=5 {
        write_song(&music.join(&format!("Ana/Nuevo/{n:02}.wav")), &song(&format!("Nueva {n}")));
    }
    let report = next_rescan(&events);
    assert_eq!((report.added, report.removed), (5, 0));
    assert_eq!(library.stats().tracks, 6);
    assert_eq!(rescans_within(&events, QUIET * 4), 0, "the burst must not cause a second rescan");
}

#[test]
fn renames_and_deletions_are_noticed() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &song("A"));
    write_song(&music.join("b.wav"), &song("B"));
    write_song(&music.join("Disco/c.wav"), &song("C"));
    let (library, _watcher, events) = watched(&music, &state);
    assert_eq!(library.stats().tracks, 3);

    fs::rename(music.join("a.wav"), music.join("renombrada.wav")).unwrap();
    let report = next_rescan(&events);
    assert_eq!((report.added, report.removed), (1, 1));
    assert_eq!(library.stats().tracks, 3);

    fs::remove_file(music.join("b.wav")).unwrap();
    let report = next_rescan(&events);
    assert_eq!(report.removed, 1);
    assert_eq!(library.stats().tracks, 2);

    fs::remove_dir_all(music.join("Disco")).unwrap();
    let report = next_rescan(&events);
    assert_eq!(report.removed, 1);
    assert_eq!(library.stats().tracks, 1);
}

#[test]
fn files_that_are_not_songs_do_not_cause_rescans() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &song("A"));
    let (library, _watcher, events) = watched(&music, &state);

    fs::write(music.join("notas.txt"), "hola").unwrap();
    fs::write(music.join(".oculta.wav"), "x").unwrap();
    fs::write(music.join("cover.jpg"), "x").unwrap();
    assert_eq!(rescans_within(&events, QUIET * 4), 0);

    write_song(&music.join("b.wav"), &song("B"));
    assert_eq!(next_rescan(&events).added, 1);
    assert_eq!(library.stats().tracks, 2);
}

#[test]
fn dropping_the_watcher_stops_everything() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &song("A"));
    let (library, watcher, events) = watched(&music, &state);
    assert!(watcher.is_active());

    drop(watcher);
    write_song(&music.join("b.wav"), &song("B"));
    assert_eq!(rescans_within(&events, QUIET * 4), 0);
    assert_eq!(library.stats().tracks, 1, "nothing rescans after the drop");
    assert!(events.try_recv().is_err(), "the thread is gone, so the channel is closed and empty");
}

#[test]
fn a_root_that_disappears_keeps_its_songs_and_comes_back() {
    let parent = TempDir::new();
    let state = TempDir::new();
    let music = TempDir::new();
    let root = parent.join("disco");
    write_song(&root.join("a.wav"), &song("A"));
    write_song(&root.join("b.wav"), &song("B"));
    let library = Arc::new(LocalLibrary::open(play_local::LocalConfig::new(vec![root.clone()], state.join("index.json"))));
    scan(&library);
    // A second, healthy root: the watcher must keep working for it.
    library.set_roots(vec![root.clone(), music.path().to_path_buf()]);
    let (sender, events) = channel();
    let watcher = library.watch_with(options(), move |event| {
        let _ = sender.send(event);
    });
    std::thread::sleep(Duration::from_millis(1000));

    // The root can be rescanned more than once while it comes and goes (its own events and the
    // periodic check), so wait for the state instead of counting reports.
    fs::remove_dir_all(&root).unwrap();
    let report = next_rescan(&events);
    assert_eq!(report.unreadable_roots.len(), 1);
    assert_eq!(report.removed, 0);
    assert_eq!(library.stats().tracks, 2, "the unplugged drive's songs stay in the library");
    assert!(watcher.is_active());

    write_song(&root.join("a.wav"), &song("A"));
    wait_until(&events, || library.stats().tracks == 1);

    write_song(&music.join("c.wav"), &song("C"));
    wait_until(&events, || library.stats().tracks == 2);
}

#[test]
fn a_root_that_does_not_exist_yet_is_watched_once_it_appears() {
    let parent = TempDir::new();
    let state = TempDir::new();
    let root = parent.join("todavia-no");
    let library = Arc::new(LocalLibrary::open(play_local::LocalConfig::new(vec![root.clone()], state.join("index.json"))));
    let (sender, events) = channel();
    let watcher = library.watch_with(options(), move |event| {
        let _ = sender.send(event);
    });
    assert_eq!(rescans_within(&events, Duration::from_secs(1)), 0);
    assert!(watcher.is_active());

    write_song(&root.join("a.wav"), &song("A"));
    next_rescan(&events);
    assert_eq!(library.stats().tracks, 1);
}

#[cfg(unix)]
#[test]
fn a_root_that_is_a_link_is_watched_through_it() {
    let real = TempDir::new();
    let links = TempDir::new();
    let state = TempDir::new();
    let link = links.join("musica");
    std::os::unix::fs::symlink(real.path(), &link).unwrap();
    let library = Arc::new(LocalLibrary::open(play_local::LocalConfig::new(vec![link.clone()], state.join("index.json"))));
    scan(&library);
    let (sender, events) = channel();
    let _watcher = library.watch_with(options(), move |event| {
        let _ = sender.send(event);
    });
    settle(&events);

    write_song(&real.join("a.wav"), &song("A"));
    assert_eq!(next_rescan(&events).added, 1);
    assert_eq!(library.stats().tracks, 1);
}
