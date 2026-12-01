//! Reads from the public Navidrome demo. Run by hand: `cargo test -j 4 -p play-subsonic -- --ignored`.
//! Only read-only calls: the demo account is shared with everyone.

use play_provider::{Provider, ProviderError, ProviderStatus, StreamRequest};
use play_subsonic::{Auth, SubsonicConfig, SubsonicProvider};

fn demo(password: &str) -> SubsonicProvider {
    let config = SubsonicConfig::new("https://demo.navidrome.org", "demo", Auth::Password(password.into()));
    SubsonicProvider::new("demo", "Navidrome demo", config).unwrap()
}

#[test]
#[ignore = "needs internet"]
fn the_public_demo_works_end_to_end() {
    let provider = demo("demo");
    let server = provider.connect().expect("ping");
    assert_eq!(server.server_type.as_deref(), Some("navidrome"));
    assert!(server.open_subsonic);
    assert_eq!(provider.status(), ProviderStatus::Connected);

    let found = provider.search("nine").expect("search");
    assert!(!found.songs.is_empty() && !found.albums.is_empty());

    let album = provider.album(&found.albums[0].id).expect("album");
    assert!(!album.tracks.is_empty());

    let track = &album.tracks[0];
    let stream = provider.stream(&track.id, &StreamRequest::default()).expect("stream with ranges");
    assert!(stream.content_length().is_some_and(|len| len > 0));

    assert!(!provider.home().expect("home").is_empty());
    assert!(!provider.library_artists().expect("artists").is_empty());
    assert!(provider.playlist("does-not-exist").is_err());
    // The demo has no lyrics for most songs.
    let lyrics = provider.lyrics_lrc(&track.id);
    assert!(matches!(lyrics, Ok(_) | Err(ProviderError::NotFound)), "{lyrics:?}");
}

#[test]
#[ignore = "needs internet"]
fn the_public_demo_refuses_a_wrong_password() {
    let provider = demo("not-the-password");
    assert_eq!(provider.connect().unwrap_err(), ProviderError::SignedOut);
    assert_eq!(provider.status(), ProviderStatus::Rejected);
}
