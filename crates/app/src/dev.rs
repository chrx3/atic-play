//! Development hooks: open the window in a given state, theme and size, with no clicks.
//!
//! They exist so a design review can capture the app at its interesting places without driving
//! the mouse. Every variable is optional and the app behaves as usual when it is not set; the
//! parsing lives here so [`crate::model::Model`], [`crate::Page`] and `main` can just ask.
//!
//! - `ATIC_PLAY_THEME=light|dark`: starting colour scheme.
//! - `ATIC_PLAY_SIZE=<width>x<height>`: starting window size, in logical pixels.
//! - `ATIC_PLAY_OPEN=<state>`: see [`Open`].
//! - `ATIC_PLAY_LYRICS_DEMO`, `ATIC_PLAY_LYRICS_AT`, `ATIC_PLAY_LYRICS_PAUSED`: see
//!   [`lyrics_demo`].
//! - `ATIC_PLAY_QUICK=speed|sleep`: the «Reproduciendo» sheet starts with the speed or the sleep
//!   timer options open (see [`quick_options`]).
//! - `ATIC_PLAY_SLOW=<factor>`: see [`slow_motion`].
//! - `ATIC_PLAY_DISPLAY=<n>|primary`: see [`pick_display`]. In a review the window opens on the
//!   second monitor by default.

/// The smallest window [`size`] will ask for: below that the rail and the page stop making sense.
const MIN_SIDE: f32 = 360.;

/// What `ATIC_PLAY_OPEN` asks the app to show. The texts are what the user would have typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Open {
    /// The start page. Also what an unknown or empty value gives.
    Home,
    /// Buscar, with the text already searched and the results showing.
    Search(String),
    /// Buscar, with the text typed and the suggestion panel open.
    Suggest(String),
    /// Buscar, with a search that finds nothing (the empty state).
    EmptySearch(String),
    /// The first album of the start page.
    Album,
    /// The first artist of the start page, or of a search for the first song's artist.
    Artist,
    /// The first playlist of the start page.
    Playlist,
    /// The first song of the start page, paused, with the playing sheet open.
    Now,
    /// Like [`Open::Now`], on the lyrics tab.
    Lyrics,
    /// Like [`Open::Now`], with the queue sheet open instead of the playing sheet.
    Queue,
    /// Biblioteca, on one of its tabs.
    Library(crate::library::LibTab),
    /// The "Acerca de Atic Play" dialog.
    About,
    /// The Preferencias dialog.
    Preferences,
    /// The Ecualizador dialog.
    Eq,
    /// The "Fuentes de música" sheet.
    Sources,
}

/// `ATIC_PLAY_SEED`: a search whose first song seeds the "now" sheet, for looking at the lyrics
/// or the sheet with a specific song instead of the first one of the start page. Only used by the
/// states that need a current song (`now`, `lyrics`, `queue`).
pub fn seed() -> Option<String> {
    let value = std::env::var("ATIC_PLAY_SEED").ok()?;
    let value = value.trim().to_string();
    if value.is_empty() {
        return None;
    }
    log::info!("seed: {value}");
    Some(value)
}

/// `ATIC_PLAY_PLAY=1`: after opening a state that has a song, start playing it. For looking at
/// the lyrics following the song without a mouse.
pub fn auto_play() -> bool {
    std::env::var("ATIC_PLAY_PLAY").is_ok_and(|value| value == "1")
}

/// What `ATIC_PLAY_LYRICS_DEMO` loads into the lyrics tab, with no network and no sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LyricsDemo {
    /// The fixture of the lyrics crate (`sample.lrc`): nine seconds, seven lines, one pause.
    Sample,
    /// A longer song of our own: a long intro, stanzas, a wrapped line and an instrumental break.
    Long,
    /// Like [`LyricsDemo::Long`], on a song whose title, artist and album are very long, with a
    /// quality badge: for looking at how long texts fit.
    LongTitle,
    /// Long lines that wrap and one line with word-level times: for watching the sung wave in
    /// slow motion (`ATIC_PLAY_SLOW` also slows the demo clock). Offline, like the rest.
    Wave,
    /// Text without times.
    Plain,
}

/// `ATIC_PLAY_LYRICS_DEMO=1|long|longtitle|wave|plain`: the lyrics of the "lyrics" state come
/// from here and not from LRCLIB, and a simulated clock plays them (looping), so the lyrics
/// screen can be reviewed and captured offline. It is meant for `ATIC_PLAY_OPEN=lyrics`.
pub fn lyrics_demo() -> Option<LyricsDemo> {
    let value = std::env::var("ATIC_PLAY_LYRICS_DEMO").ok()?;
    let demo = parse_lyrics_demo(&value);
    if demo.is_none() && !value.trim().is_empty() && value.trim() != "0" {
        log::warn!(
            "ATIC_PLAY_LYRICS_DEMO «{}» is not 1, long, longtitle, wave or plain",
            value.trim()
        );
    }
    demo
}

/// One `ATIC_PLAY_LYRICS_DEMO` value.
pub fn parse_lyrics_demo(value: &str) -> Option<LyricsDemo> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "sample" => Some(LyricsDemo::Sample),
        "long" => Some(LyricsDemo::Long),
        "longtitle" => Some(LyricsDemo::LongTitle),
        "wave" => Some(LyricsDemo::Wave),
        "plain" => Some(LyricsDemo::Plain),
        _ => None,
    }
}

/// `ATIC_PLAY_SEED_COLOR=#rrggbb`: the colour the theme is made from, whatever the cover says, to
/// see how the app looks with a green, a red or a blue cover.
pub fn seed_color() -> Option<gpui::Hsla> {
    let value = std::env::var("ATIC_PLAY_SEED_COLOR").ok()?;
    let parsed = parse_seed_color(&value);
    if parsed.is_none() {
        log::warn!("ATIC_PLAY_SEED_COLOR «{}» is not #rrggbb", value.trim());
    }
    parsed
}

/// One `ATIC_PLAY_SEED_COLOR` value: `#rrggbb` (the `#` is optional).
pub fn parse_seed_color(value: &str) -> Option<gpui::Hsla> {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|rgb| gpui::rgb(rgb).into())
}

/// `ATIC_PLAY_LYRICS_AT=<seconds>`: where the demo starts. Zero when it is missing.
pub fn lyrics_demo_start() -> f32 {
    std::env::var("ATIC_PLAY_LYRICS_AT")
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.)
        .unwrap_or(0.)
}

/// `ATIC_PLAY_LYRICS_PAUSED=1`: the demo starts paused (the simulated clock stands still).
pub fn lyrics_demo_paused() -> bool {
    std::env::var("ATIC_PLAY_LYRICS_PAUSED").is_ok_and(|value| value == "1")
}

/// How fast the demo clock of [`lyrics_demo`] runs: at full speed, or slowed down together
/// with the animations when `ATIC_PLAY_SLOW` asks for slow motion, so the wave can be watched
/// letter by letter.
pub fn lyrics_demo_speed() -> f32 {
    slow_motion().map_or(1., |factor| 1. / factor)
}

/// `ATIC_PLAY_QUICK=speed|sleep`: which options of the sheet start open, as (speed, sleep), so
/// they can be looked at in a review without a click.
pub fn quick_options() -> (bool, bool) {
    match std::env::var("ATIC_PLAY_QUICK").ok().as_deref().map(str::trim) {
        Some("speed") => (true, false),
        Some("sleep") => (false, true),
        _ => (false, false),
    }
}

/// `ATIC_PLAY_SLOW=<factor>`: every animation of the app runs that many times slower (2 to 20),
/// to look at the frames in between. `None` when it is missing or not a number above 1.
pub fn slow_motion() -> Option<f32> {
    let value = std::env::var("ATIC_PLAY_SLOW").ok()?;
    let factor = value.trim().parse::<f32>().ok()?;
    (factor.is_finite() && factor > 1.).then(|| factor.min(20.))
}

/// Which monitor `ATIC_PLAY_DISPLAY` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayChoice {
    /// The main monitor (the first one the system lists).
    Primary,
    /// The monitor at this position (from 0) of the system's list.
    Index(usize),
}

/// One `ATIC_PLAY_DISPLAY` value: `primary` or a number from 0.
pub fn parse_display(value: &str) -> Option<DisplayChoice> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("primary") {
        return Some(DisplayChoice::Primary);
    }
    value.parse::<usize>().ok().map(DisplayChoice::Index)
}

/// `ATIC_PLAY_DISPLAY=<n>|primary`: forces the monitor the window opens on.
pub fn display_choice() -> Option<DisplayChoice> {
    let value = std::env::var("ATIC_PLAY_DISPLAY").ok()?;
    let choice = parse_display(&value);
    if choice.is_none() {
        log::warn!("ATIC_PLAY_DISPLAY «{}» is not primary or a number", value.trim());
    }
    choice
}

/// Whether the app was launched to be reviewed and not to be used: any of the review hooks is on
/// (`ATIC_PLAY_OPEN`, `ATIC_PLAY_SEED`, `ATIC_PLAY_LYRICS_DEMO`, `ATIC_PLAY_SOURCE=fake`).
/// `var` reads an environment variable.
pub fn is_review(var: impl Fn(&str) -> Option<String>) -> bool {
    ["ATIC_PLAY_OPEN", "ATIC_PLAY_SEED", "ATIC_PLAY_LYRICS_DEMO"]
        .iter()
        .any(|name| var(name).is_some())
        || var("ATIC_PLAY_SOURCE").is_some_and(|value| value.trim() == "fake")
}

/// [`is_review`] on the real environment.
pub fn review_mode() -> bool {
    is_review(|name| std::env::var(name).ok())
}

/// Whether this launch puts the window somewhere of its own choosing, so what the user saved
/// about their window is neither used nor overwritten.
pub fn places_window() -> bool {
    review_mode() || std::env::var_os("ATIC_PLAY_DISPLAY").is_some()
}

/// Which of `count` monitors the window opens on: the one asked for (the main one if there is no
/// such monitor), else the second one in a review (so the user's own work stays where it is),
/// else the main one. An index from 0 in the system's order.
pub fn pick_display(count: usize, wanted: Option<DisplayChoice>, review: bool) -> usize {
    match wanted {
        Some(DisplayChoice::Primary) => 0,
        Some(DisplayChoice::Index(index)) if index < count => index,
        Some(DisplayChoice::Index(_)) => 0,
        None if review && count >= 2 => 1,
        None => 0,
    }
}

/// A window of `size` in the middle of `display` (made smaller if the monitor is).
pub fn centered_in(
    display: gpui::Bounds<gpui::Pixels>,
    size: gpui::Size<gpui::Pixels>,
) -> gpui::Bounds<gpui::Pixels> {
    let size = size.min(&display.size);
    let center = display.center();
    gpui::Bounds::new(
        gpui::point(center.x - size.width / 2., center.y - size.height / 2.),
        size,
    )
}

/// `ATIC_PLAY_OPEN`, parsed and logged. `home` when it is missing or not understood.
pub fn open() -> Open {
    let Ok(value) = std::env::var("ATIC_PLAY_OPEN") else {
        return Open::Home;
    };
    match parse_open(&value) {
        Some(open) => {
            log::info!("open: {open:?}");
            open
        }
        None => {
            log::warn!(
                "ATIC_PLAY_OPEN «{}» is not a known state; opening home",
                value.trim()
            );
            Open::Home
        }
    }
}

/// `light` and `dark` (any case) become the starting scheme; anything else is not understood.
pub fn parse_theme(value: &str) -> Option<bool> {
    match value.trim() {
        value if value.eq_ignore_ascii_case("light") => Some(false),
        value if value.eq_ignore_ascii_case("dark") => Some(true),
        _ => None,
    }
}

/// `ATIC_PLAY_THEME`, then the saved preference, then the system, with the older `M3_MODE=dark`
/// kept as a last fallback. Light by default.
pub fn dark() -> bool {
    if let Ok(value) = std::env::var("ATIC_PLAY_THEME") {
        match parse_theme(&value) {
            Some(dark) => {
                log::info!(
                    "theme: {} (ATIC_PLAY_THEME)",
                    if dark { "dark" } else { "light" }
                );
                return dark;
            }
            None => log::warn!(
                "ATIC_PLAY_THEME «{}» is not light or dark; using the saved preference",
                value.trim()
            ),
        }
    }
    if let Some(dark) = crate::settings::dark() {
        log::info!("theme: {} (saved)", if dark { "dark" } else { "light" });
        return dark;
    }
    if let Some(dark) = system_dark() {
        log::info!("theme: {} (system)", if dark { "dark" } else { "light" });
        return dark;
    }
    legacy_dark()
}

/// The system appearance, once the window told us what it is.
static SYSTEM_DARK: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);

/// Records what Windows says the app should look like (`window.appearance()`), before the model
/// is built. `-1` (unknown) leaves the question to `M3_MODE`.
pub fn set_system_dark(dark: bool) {
    SYSTEM_DARK.store(dark as i8, std::sync::atomic::Ordering::Relaxed);
}

fn system_dark() -> Option<bool> {
    match SYSTEM_DARK.load(std::sync::atomic::Ordering::Relaxed) {
        -1 => None,
        value => Some(value == 1),
    }
}

/// Whether the theme is the user's choice (from the environment or the file) or the system's:
/// only the second one follows the appearance while the app is open.
pub fn theme_follows_system() -> bool {
    if std::env::var("ATIC_PLAY_THEME")
        .ok()
        .is_some_and(|value| parse_theme(&value).is_some())
    {
        return false;
    }
    crate::settings::dark().is_none()
}

fn legacy_dark() -> bool {
    std::env::var("M3_MODE").is_ok_and(|v| v == "dark")
}

/// One `open` value, without the environment around it.
pub fn parse_open(value: &str) -> Option<Open> {
    let value = value.trim();
    if value.is_empty() {
        return Some(Open::Home);
    }
    let (name, text) = match value.split_once(':') {
        Some((name, text)) => (name.trim(), text.trim()),
        None => (value, ""),
    };
    let open = match name.to_ascii_lowercase().as_str() {
        "home" => Open::Home,
        "search" => Open::Search(demo_text(text, "amber")),
        "suggest" => Open::Suggest(demo_text(text, "amber")),
        "empty-search" => Open::EmptySearch(demo_text(text, "zzzz")),
        "album" => Open::Album,
        "artist" => Open::Artist,
        "playlist" => Open::Playlist,
        "now" => Open::Now,
        "lyrics" => Open::Lyrics,
        "queue" => Open::Queue,
        "library" => Open::Library(crate::library::LibTab::from_name(text).unwrap_or_default()),
        "about" => Open::About,
        "preferences" => Open::Preferences,
        "eq" | "ecualizador" => Open::Eq,
        "sources" | "fuentes" => Open::Sources,
        _ => return None,
    };
    Some(open)
}

/// A state that needs text still has something to show when none was given.
fn demo_text(text: &str, fallback: &str) -> String {
    if text.is_empty() {
        fallback.to_string()
    } else {
        text.to_string()
    }
}

/// `<width>x<height>`, in logical pixels. Round numbers, at least [`MIN_SIDE`] on each side.
pub fn parse_size(value: &str) -> Option<(f32, f32)> {
    let value = value.trim();
    let (width, height) = value.split_once(['x', 'X', '×'])?;
    let width: f32 = width.trim().parse().ok()?;
    let height: f32 = height.trim().parse().ok()?;
    (width >= MIN_SIDE && height >= MIN_SIDE).then(|| (width.round(), height.round()))
}

/// `ATIC_PLAY_SIZE`; `None` keeps the default window size.
pub fn size() -> Option<(f32, f32)> {
    let value = std::env::var("ATIC_PLAY_SIZE").ok()?;
    match parse_size(&value) {
        Some(size) => {
            log::info!("window size: {}x{}", size.0, size.1);
            Some(size)
        }
        None => {
            log::warn!(
                "ATIC_PLAY_SIZE «{}» is not <width>x<height> ({MIN_SIDE} or more); keeping the default",
                value.trim()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_states_parse() {
        assert_eq!(parse_open("home"), Some(Open::Home));
        assert_eq!(parse_open("  "), Some(Open::Home));
        assert_eq!(
            parse_open("search: body to body "),
            Some(Open::Search("body to body".into()))
        );
        assert_eq!(
            parse_open("SUGGEST:amber"),
            Some(Open::Suggest("amber".into()))
        );
        assert_eq!(parse_open("sources"), Some(Open::Sources));
        assert_eq!(parse_open("album"), Some(Open::Album));
        assert_eq!(parse_open("artist"), Some(Open::Artist));
        assert_eq!(parse_open("playlist"), Some(Open::Playlist));
        assert_eq!(parse_open("now"), Some(Open::Now));
        assert_eq!(parse_open("lyrics"), Some(Open::Lyrics));
        assert_eq!(parse_open("queue"), Some(Open::Queue));
        assert_eq!(
            parse_open("library"),
            Some(Open::Library(crate::library::LibTab::Liked))
        );
        assert_eq!(
            parse_open("library:listas"),
            Some(Open::Library(crate::library::LibTab::Playlists))
        );
        assert_eq!(
            parse_open("library:HISTORIAL"),
            Some(Open::Library(crate::library::LibTab::History))
        );
        assert_eq!(
            parse_open("empty-search"),
            Some(Open::EmptySearch("zzzz".into()))
        );
        assert_eq!(parse_open("shelf"), None);
    }

    #[test]
    fn open_states_without_text_still_have_something_to_show() {
        assert_eq!(parse_open("search:"), Some(Open::Search("amber".into())));
        assert_eq!(parse_open("suggest:"), Some(Open::Suggest("amber".into())));
        assert_eq!(
            parse_open("empty-search:"),
            Some(Open::EmptySearch("zzzz".into()))
        );
    }

    #[test]
    fn the_lyrics_demo_parses() {
        assert_eq!(parse_lyrics_demo("1"), Some(LyricsDemo::Sample));
        assert_eq!(parse_lyrics_demo(" Long "), Some(LyricsDemo::Long));
        assert_eq!(parse_lyrics_demo("plain"), Some(LyricsDemo::Plain));
        assert_eq!(parse_lyrics_demo("wave"), Some(LyricsDemo::Wave));
        assert_eq!(parse_lyrics_demo("LongTitle"), Some(LyricsDemo::LongTitle));
        assert_eq!(parse_lyrics_demo("0"), None);
        assert_eq!(parse_lyrics_demo(""), None);
        assert_eq!(parse_lyrics_demo("karaoke"), None);
    }

    #[test]
    fn the_seed_color_is_a_hex_triplet() {
        let green = parse_seed_color("#3aa656").unwrap();
        let rgba = gpui::Rgba::from(green);
        assert!((rgba.g - 0xa6 as f32 / 255.).abs() < 0.01 && rgba.r < rgba.g);
        assert_eq!(parse_seed_color(" 3AA656 "), parse_seed_color("#3aa656"));
        assert_eq!(parse_seed_color("#3aa65"), None);
        assert_eq!(parse_seed_color("#3aa6566"), None);
        assert_eq!(parse_seed_color("#zzzzzz"), None);
        assert_eq!(parse_seed_color("verde"), None);
        assert_eq!(parse_seed_color(""), None);
    }

    #[test]
    fn the_display_is_chosen_by_count_review_and_variable() {
        // One monitor: that one, whatever is asked.
        assert_eq!(pick_display(1, None, true), 0);
        assert_eq!(pick_display(1, None, false), 0);
        assert_eq!(pick_display(1, Some(DisplayChoice::Index(1)), true), 0);
        // Two: the second one in a review, the main one otherwise.
        assert_eq!(pick_display(2, None, true), 1);
        assert_eq!(pick_display(2, None, false), 0);
        assert_eq!(pick_display(3, None, true), 1);
        // The variable wins over the mode.
        assert_eq!(pick_display(2, Some(DisplayChoice::Primary), true), 0);
        assert_eq!(pick_display(3, Some(DisplayChoice::Index(2)), true), 2);
        assert_eq!(pick_display(2, Some(DisplayChoice::Index(1)), false), 1);
        // An index that does not exist goes back to the main one.
        assert_eq!(pick_display(2, Some(DisplayChoice::Index(5)), true), 0);
        assert_eq!(pick_display(0, None, true), 0);
    }

    #[test]
    fn the_display_variable_parses() {
        assert_eq!(parse_display("primary"), Some(DisplayChoice::Primary));
        assert_eq!(parse_display(" PRIMARY "), Some(DisplayChoice::Primary));
        assert_eq!(parse_display("0"), Some(DisplayChoice::Index(0)));
        assert_eq!(parse_display(" 2 "), Some(DisplayChoice::Index(2)));
        assert_eq!(parse_display("second"), None);
        assert_eq!(parse_display("-1"), None);
    }

    #[test]
    fn a_launch_is_a_review_when_any_hook_is_on() {
        let with = |name: &'static str, value: &'static str| {
            move |asked: &str| (asked == name).then(|| value.to_string())
        };
        assert!(!is_review(|_| None));
        assert!(is_review(with("ATIC_PLAY_OPEN", "lyrics")));
        assert!(is_review(with("ATIC_PLAY_SEED", "amber")));
        assert!(is_review(with("ATIC_PLAY_LYRICS_DEMO", "1")));
        assert!(is_review(with("ATIC_PLAY_SOURCE", "fake")));
        // The real source is not a review, and neither are the settings of the window.
        assert!(!is_review(with("ATIC_PLAY_SOURCE", "yt")));
        assert!(!is_review(with("ATIC_PLAY_SIZE", "800x600")));
        assert!(!is_review(with("ATIC_PLAY_THEME", "dark")));
    }

    #[test]
    fn the_window_is_centered_in_the_display_it_goes_to() {
        use gpui::{Bounds, point, px, size};
        // A second monitor to the left of the main one, with its own origin.
        let display = Bounds::new(point(px(-1344.), px(120.)), size(px(1344.), px(840.)));
        let window = centered_in(display, size(px(1100.), px(780.)));
        assert_eq!(window.size, size(px(1100.), px(780.)));
        assert_eq!(window.origin, point(px(-1344. + 122.), px(120. + 30.)));
        assert!(display.contains(&window.origin));
        assert_eq!(window.center(), display.center());
        // A window bigger than the monitor shrinks to it instead of hanging out.
        let big = centered_in(display, size(px(2000.), px(1000.)));
        assert_eq!(big, display);
    }

    #[test]
    fn sizes_parse_in_both_x_and_reject_nonsense() {
        assert_eq!(parse_size("800x600"), Some((800., 600.)));
        assert_eq!(parse_size(" 1024 X 720 "), Some((1024., 720.)));
        assert_eq!(parse_size("1280×800"), Some((1280., 800.)));
        assert_eq!(parse_size("1024x720.4"), Some((1024., 720.)));
        assert_eq!(parse_size("100x100"), None);
        assert_eq!(parse_size("1280"), None);
        assert_eq!(parse_size("ancho x alto"), None);
    }

    #[test]
    fn theme_is_light_or_dark_in_any_case() {
        assert_eq!(parse_theme("dark"), Some(true));
        assert_eq!(parse_theme(" DARK "), Some(true));
        assert_eq!(parse_theme("light"), Some(false));
        assert_eq!(parse_theme("blue"), None);
    }
}
