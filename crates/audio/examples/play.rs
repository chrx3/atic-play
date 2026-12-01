//! Plays a song and shows what the engine is doing.
//!
//! ```text
//! cargo run -p play-audio --example play -- https://example.test/song.m4a
//! cargo run -p play-audio --example play -- ./song.m4a
//! ```
//!
//! A local file is opened directly (any format the engine decodes: FLAC, WAV, MP3, M4A...); a URL
//! is read in byte ranges over the network.
//!
//! The sound is muted: this is a diagnostic, the state and the position are what it shows. Set
//! `PLAY_VOLUME` (say `0.8`) to listen anyway.

use std::time::{Duration, Instant};

use play_audio::{Event, Player, Source, TrackOptions};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(what) = args.next() else {
        eprintln!("uso: play <url o archivo de audio>");
        std::process::exit(2);
    };

    println!("reproduciendo {what}");

    let player = Player::new()?;
    // Muted by default: the example shows the state and the position, not the music.
    let volume = std::env::var("PLAY_VOLUME")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0.0);
    player.set_volume(volume);
    if what.starts_with("http://") || what.starts_with("https://") {
        player.load(Source {
            url: what,
            headers: Vec::new(),
            content_length: None,
            gain_db: 0.0,
        });
    } else {
        player.load_file(what, TrackOptions::default());
    }

    // Ten seconds of music.
    wait(&player, Duration::from_secs(10));
    println!("  formato: {:?}", player.current_format());

    // Jump to the middle of the song.
    println!("\n-- saltando a 30 s --");
    player.seek(Duration::from_secs(30));
    wait(&player, Duration::from_secs(2));

    // Pause for two seconds: the position must not move.
    println!("\n-- pausando --");
    player.pause();
    wait(&player, Duration::from_secs(2));

    // And on.
    println!("\n-- continuando --");
    player.play();
    wait(&player, Duration::from_secs(3));

    println!("\n-- terminando --");
    player.stop();
    Ok(())
}

/// Waits, printing the position and whatever the engine reports.
fn wait(player: &Player, how_long: Duration) {
    let until = Instant::now() + how_long;
    let mut last = Duration::ZERO;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
        let position = player.position();
        if position.abs_diff(last) >= Duration::from_millis(200) {
            println!("  {:>6.1?}  {:?}", position, player.state());
            last = position;
        }
        for event in player.poll_events() {
            match event {
                Event::State(state) => println!("  estado: {state:?}"),
                Event::Duration(duration) => println!("  duración: {duration:?}"),
                Event::Error(error) => println!("  error: {error}"),
            }
        }
    }
}
