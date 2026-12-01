//! Reads from the public Jellyfin demo. Run by hand:
//! `cargo test -j 4 -p play-jellyfin -- --ignored`.
//! Only read-only calls: the demo account is shared with everyone.

use play_jellyfin::{Auth, JellyfinConfig, JellyfinProvider};
use play_provider::{Provider, StreamRequest};

fn demo() -> JellyfinProvider {
    let config = JellyfinConfig::new("https://demo.jellyfin.org/stable", "demo", Auth::Password(String::new()));
    JellyfinProvider::new("demo", "Jellyfin demo", config).unwrap()
}

#[test]
#[ignore = "needs internet"]
fn the_public_demo_works_end_to_end() {
    let provider = demo();
    let server = provider.connect().expect("connect");
    assert_eq!(server.name, "Stable Demo");
    assert!(server.version.is_some_and(|version| !version.is_empty()));

    let found = provider.search("thunder").expect("search");
    assert!(!found.songs.is_empty());

    let track = &found.songs[0];
    let stream = provider.stream(&track.id, &StreamRequest::default()).expect("stream with ranges");
    assert!(stream.content_length().is_some_and(|len| len > 0));

    assert!(!provider.home().expect("home").is_empty());
    assert!(!provider.library_artists().expect("artists").is_empty());
    assert!(provider.playlist("does-not-exist").is_err());
    // The demo has few lyrics: either some LRC or a clean NotFound.
    let lyrics = provider.lyrics_lrc(&track.id);
    assert!(lyrics.is_ok() || lyrics == Err(play_jellyfin::ProviderError::NotFound), "{lyrics:?}");
}

#[test]
#[ignore = "needs internet"]
fn the_public_demo_refuses_a_wrong_password() {
    let config = JellyfinConfig::new("https://demo.jellyfin.org/stable", "demo", Auth::Password("not-the-password".into()));
    let provider = JellyfinProvider::new("demo", "Jellyfin demo", config).unwrap();
    assert_eq!(provider.connect().unwrap_err(), play_jellyfin::ProviderError::SignedOut);
}
