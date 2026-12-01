//! Living in the macOS menu bar: a status item with the quick controls, and a window that hides
//! instead of ending the app.
//!
//! The first half is plain logic (what the menu says, what is enabled, whether closing the window
//! hides or quits) so it can be tested without AppKit. The second half, `native`, is the AppKit
//! side: an `NSStatusItem` with an `NSMenu`. Its items only send a [`TrayCommand`] through a
//! channel; the shell drains it on its tick and calls the same `Model` actions the keys and the
//! system media panel use, exactly like `media_controls` does.
//!
//! Windows and Linux keep their behavior (closing the last window quits); a system-tray icon for
//! Windows is still to do.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use play_provider::Track;

use crate::settings::MenuBarPrefs;

/// What the first line of the menu says when there is no song.
pub const NOTHING_PLAYING: &str = "Nada sonando";

/// The first line of the menu is cut to this many characters: a long title would make the menu
/// as wide as the screen.
const LINE_MAX_CHARS: usize = 46;
/// The most of that the artist may take, so a long title does not push it out.
const ARTIST_MAX_CHARS: usize = 18;
/// The least a title keeps when the artist takes its share.
const TITLE_MIN_CHARS: usize = 12;
const SEPARATOR: &str = " — ";

/// Cuts `text` to `max` characters, ending with an ellipsis when something was left out.
pub fn shorten(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// "Título — Artista", cut so the whole line fits: the title gives way first, but never below
/// [`TITLE_MIN_CHARS`]. Without an artist it is the title alone.
pub fn now_line(title: &str, artist: &str) -> String {
    let (title, artist) = (title.trim(), artist.trim());
    if title.is_empty() {
        return NOTHING_PLAYING.to_string();
    }
    if artist.is_empty() {
        return shorten(title, LINE_MAX_CHARS);
    }
    let total = title.chars().count() + SEPARATOR.chars().count() + artist.chars().count();
    if total <= LINE_MAX_CHARS {
        return format!("{title}{SEPARATOR}{artist}");
    }
    let artist = shorten(artist, ARTIST_MAX_CHARS);
    let room = LINE_MAX_CHARS
        .saturating_sub(SEPARATOR.chars().count() + artist.chars().count())
        .max(TITLE_MIN_CHARS);
    format!("{}{SEPARATOR}{artist}", shorten(title, room))
}

/// What the menu shows and which of its items work.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrayState {
    /// The disabled first line.
    pub line: String,
    /// There is a song (playing, paused or restored): the transport items make sense.
    pub has_track: bool,
    pub playing: bool,
    /// The song's source takes "Me gusta" (and the user can use it).
    pub can_like: bool,
    pub liked: bool,
}

impl TrayState {
    pub fn of(
        track: Option<&Track>,
        playing: bool,
        can_like: bool,
        liked: bool,
    ) -> Self {
        match track {
            Some(track) => Self {
                line: now_line(&track.title, &track.artist),
                has_track: true,
                playing,
                can_like,
                liked: can_like && liked,
            },
            None => Self { line: NOTHING_PLAYING.to_string(), ..Self::default() },
        }
    }

    /// The label of the play button: it names what pressing it does.
    pub fn toggle_label(&self) -> &'static str {
        if self.playing { "Pausar" } else { "Reproducir" }
    }

    pub fn like_label(&self) -> &'static str {
        if self.liked { "Quitar de Me gusta" } else { "Me gusta" }
    }

    /// Whether `command` can be pressed right now. Showing the window, the preferences and quitting
    /// always work; the rest need a song.
    pub fn enabled(&self, command: TrayCommand) -> bool {
        match command {
            TrayCommand::TogglePlay | TrayCommand::Next | TrayCommand::Previous => self.has_track,
            TrayCommand::ToggleLike => self.has_track && self.can_like,
            TrayCommand::Show | TrayCommand::Preferences | TrayCommand::Quit => true,
        }
    }
}

/// What an item of the menu asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    TogglePlay,
    Next,
    Previous,
    ToggleLike,
    Show,
    Preferences,
    Quit,
}

impl TrayCommand {
    /// The `NSMenuItem` tag that carries the command back to the action.
    pub fn tag(self) -> isize {
        match self {
            Self::TogglePlay => 1,
            Self::Next => 2,
            Self::Previous => 3,
            Self::ToggleLike => 4,
            Self::Show => 5,
            Self::Preferences => 6,
            Self::Quit => 7,
        }
    }

    pub fn from_tag(tag: isize) -> Option<Self> {
        Some(match tag {
            1 => Self::TogglePlay,
            2 => Self::Next,
            3 => Self::Previous,
            4 => Self::ToggleLike,
            5 => Self::Show,
            6 => Self::Preferences,
            7 => Self::Quit,
            _ => return None,
        })
    }
}

/// What closing the window (the red button, Cmd+W) does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// Put the window away; the app, the sound and the menu bar item stay.
    Hide,
    /// Close it, which ends the app like it always did.
    Quit,
}

/// Hide when the user asked for the app to stay, and there is a reason to: the menu bar item to
/// get back to it, or music that would be cut. With neither, a hidden app would only be a Dock
/// icon with nothing to do, so closing quits.
pub fn close_action(prefs: MenuBarPrefs, playing: bool) -> CloseAction {
    if prefs.keep_playing_on_close && (prefs.show_icon || playing) {
        CloseAction::Hide
    } else {
        CloseAction::Quit
    }
}

#[cfg(target_os = "macos")]
pub use native::{Tray, guard_close, request_close, show_window};

// ---------------------------------------------------------------- macOS

/// The AppKit side. Everything here runs on the main thread, which is also the UI thread.
#[cfg(target_os = "macos")]
mod native {
    use std::sync::mpsc::{Receiver, Sender, channel};

    use gpui::{App, Entity, Global, WeakEntity, Window};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObjectProtocol};
    use objc2::{DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
        NSVariableStatusItemLength,
    };
    use objc2_foundation::NSString;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::{CloseAction, TrayCommand, TrayState, close_action};
    use crate::model::Model;
    use crate::settings;

    define_class!(
        /// The target of every menu item: it turns the press into a command for the shell.
        #[unsafe(super(objc2_foundation::NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "AticPlayTrayTarget"]
        #[ivars = Sender<TrayCommand>]
        struct TrayTarget;

        impl TrayTarget {
            #[unsafe(method(trayAction:))]
            fn tray_action(&self, item: &NSMenuItem) {
                if let Some(command) = TrayCommand::from_tag(item.tag()) {
                    let _ = self.ivars().send(command);
                }
            }
        }

        unsafe impl NSObjectProtocol for TrayTarget {}
    );

    impl TrayTarget {
        fn new(mtm: MainThreadMarker, sender: Sender<TrayCommand>) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(sender);
            // SAFETY: plain `NSObject` init on a freshly allocated instance.
            unsafe { msg_send![super(this), init] }
        }
    }

    /// An SF Symbol (macOS 11+, the app needs 13) as a template image: it follows the light and
    /// dark appearance of the menu bar by itself.
    fn symbol(name: &str, description: &str) -> Option<Retained<NSImage>> {
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(name),
            Some(&NSString::from_str(description)),
        );
        if image.is_none() {
            log::warn!("menu bar: SF Symbol «{name}» is not available");
        }
        let image = image?;
        image.setTemplate(true);
        Some(image)
    }

    /// One item of the menu, wired to the target. The tag says which command it is.
    fn item(
        mtm: MainThreadMarker,
        target: &TrayTarget,
        title: &str,
        command: TrayCommand,
    ) -> Retained<NSMenuItem> {
        // SAFETY: `trayAction:` is implemented by `TrayTarget` with the signature a menu action
        // has (one object argument).
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(sel!(trayAction:)),
                &NSString::from_str(""),
            )
        };
        let target: &AnyObject = target;
        // SAFETY: the target outlives the menu (the `StatusItem` owns both).
        unsafe { item.setTarget(Some(target)) };
        item.setTag(command.tag());
        item
    }

    /// The status item, its menu, and the items that change with what plays.
    struct StatusItem {
        bar: Retained<NSStatusBar>,
        item: Retained<NSStatusItem>,
        line: Retained<NSMenuItem>,
        toggle: Retained<NSMenuItem>,
        next: Retained<NSMenuItem>,
        previous: Retained<NSMenuItem>,
        like: Retained<NSMenuItem>,
        /// Kept alive: menu items hold their target weakly.
        _target: Retained<TrayTarget>,
        _menu: Retained<NSMenu>,
    }

    impl StatusItem {
        fn new(mtm: MainThreadMarker, sender: Sender<TrayCommand>) -> Self {
            let target = TrayTarget::new(mtm, sender);
            let menu = NSMenu::new(mtm);
            // Enabled or not is decided by `apply`, not by AppKit looking for a validator.
            menu.setAutoenablesItems(false);

            let line = item(mtm, &target, super::NOTHING_PLAYING, TrayCommand::Show);
            line.setEnabled(false);
            let toggle = item(mtm, &target, "Reproducir", TrayCommand::TogglePlay);
            let next = item(mtm, &target, "Siguiente", TrayCommand::Next);
            let previous = item(mtm, &target, "Anterior", TrayCommand::Previous);
            let like = item(mtm, &target, "Me gusta", TrayCommand::ToggleLike);
            let show = item(mtm, &target, "Mostrar Atic Play", TrayCommand::Show);
            let preferences = item(mtm, &target, "Preferencias…", TrayCommand::Preferences);
            let quit = item(mtm, &target, "Salir de Atic Play", TrayCommand::Quit);

            menu.addItem(&line);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&toggle);
            menu.addItem(&next);
            menu.addItem(&previous);
            menu.addItem(&like);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&show);
            menu.addItem(&preferences);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            menu.addItem(&quit);

            let bar = NSStatusBar::systemStatusBar();
            let status = bar.statusItemWithLength(NSVariableStatusItemLength);
            if let Some(button) = status.button(mtm) {
                match symbol("music.note", "Atic Play") {
                    Some(image) => button.setImage(Some(&image)),
                    // The symbol exists since macOS 11; this is only a safety net.
                    None => button.setTitle(&NSString::from_str("♪")),
                }
                button.setToolTip(Some(&NSString::from_str("Atic Play")));
            }
            status.setMenu(Some(&menu));

            Self {
                bar,
                item: status,
                line,
                toggle,
                next,
                previous,
                like,
                _target: target,
                _menu: menu,
            }
        }

        /// Writes what changed between `before` and `state` into the items.
        fn apply(&self, before: Option<&TrayState>, state: &TrayState) {
            if before.is_none_or(|before| before.line != state.line) {
                self.line.setTitle(&NSString::from_str(&state.line));
            }
            if before.is_none_or(|before| before.playing != state.playing) {
                self.toggle.setTitle(&NSString::from_str(state.toggle_label()));
            }
            if before.is_none_or(|before| before.liked != state.liked) {
                self.like.setTitle(&NSString::from_str(state.like_label()));
            }
            self.toggle.setEnabled(state.enabled(TrayCommand::TogglePlay));
            self.next.setEnabled(state.enabled(TrayCommand::Next));
            self.previous.setEnabled(state.enabled(TrayCommand::Previous));
            self.like.setEnabled(state.enabled(TrayCommand::ToggleLike));
        }
    }

    impl Drop for StatusItem {
        fn drop(&mut self) {
            self.bar.removeStatusItem(&self.item);
        }
    }

    /// The menu bar item with the quick controls. It exists while the preference is on, and only
    /// touches AppKit when what it shows changes.
    pub struct Tray {
        sender: Sender<TrayCommand>,
        receiver: Receiver<TrayCommand>,
        item: Option<StatusItem>,
        shown: Option<TrayState>,
    }

    impl Tray {
        pub fn new() -> Self {
            let (sender, receiver) = channel();
            Self { sender, receiver, item: None, shown: None }
        }

        /// The items pressed since the last call, to be run on the UI thread.
        pub fn drain(&self) -> Vec<TrayCommand> {
            self.receiver.try_iter().collect()
        }

        /// Shows or removes the item as the preference says, and brings the menu up to date.
        pub fn sync(&mut self, visible: bool, state: &TrayState) {
            if !visible {
                if self.item.take().is_some() {
                    self.shown = None;
                    log::info!("menu bar: item removed");
                }
                return;
            }
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            if self.item.is_none() {
                self.item = Some(StatusItem::new(mtm, self.sender.clone()));
                self.shown = None;
                log::info!("menu bar: item added");
            }
            if self.shown.as_ref() == Some(state) {
                return;
            }
            if let Some(item) = &self.item {
                item.apply(self.shown.as_ref(), state);
            }
            self.shown = Some(state.clone());
        }
    }

    /// Which model decides whether closing the window hides it (it knows if music plays).
    struct CloseContext(WeakEntity<Model>);

    impl Global for CloseContext {}

    /// Makes the red button of `window` ask [`request_close`] instead of closing right away.
    pub fn guard_close(window: &Window, model: &Entity<Model>, cx: &mut App) {
        cx.set_global(CloseContext(model.downgrade()));
        window.on_window_should_close(cx, request_close);
    }

    /// Whether the window should really close now. When the app is meant to stay, it hides the
    /// window and says no; otherwise it says yes and the app ends with its last window.
    pub fn request_close(window: &mut Window, cx: &mut App) -> bool {
        let Some(CloseContext(model)) = cx.try_global::<CloseContext>() else {
            return true;
        };
        let playing = model.read_with(cx, |model, _| model.playing).unwrap_or(false);
        match close_action(settings::menu_bar(), playing) {
            CloseAction::Quit => true,
            CloseAction::Hide => {
                if !hide_window(window) {
                    // No window to put away by itself: hiding the whole app is the next best.
                    cx.hide();
                }
                false
            }
        }
    }

    /// The `NSWindow` behind `window`, through its content view.
    fn ns_window(window: &Window) -> Option<Retained<AnyObject>> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: the handle holds the window's `NSView`, alive while `window` is.
        let view = unsafe { handle.ns_view.cast::<AnyObject>().as_ref() };
        unsafe { msg_send![view, window] }
    }

    /// Takes the window off the screen without closing it: the state, the size and the place it
    /// had are all kept, and AppKit stops asking it for frames while it is hidden.
    fn hide_window(window: &Window) -> bool {
        let Some(ns_window) = ns_window(window) else {
            return false;
        };
        // SAFETY: `orderOut:` takes the sender, which may be nil.
        unsafe {
            let _: () = msg_send![&*ns_window, orderOut: std::ptr::null_mut::<AnyObject>()];
        }
        true
    }

    /// Brings the app and its window back, wherever they were: hidden by the red button, hidden
    /// with Cmd+H or minimized.
    pub fn show_window(cx: &mut App) {
        if let Some(mtm) = MainThreadMarker::new() {
            NSApplication::sharedApplication(mtm).unhide(None);
        }
        cx.activate(true);
        let Some(handle) = cx.windows().into_iter().next() else {
            return;
        };
        handle
            .update(cx, |_, window, _| {
                if let Some(ns_window) = ns_window(window) {
                    // SAFETY: plain window messages; `deminiaturize:` takes the sender (nil).
                    unsafe {
                        let minimized: bool = msg_send![&*ns_window, isMiniaturized];
                        if minimized {
                            let _: () = msg_send![
                                &*ns_window,
                                deminiaturize: std::ptr::null_mut::<AnyObject>()
                            ];
                        }
                    }
                }
                window.activate_window();
            })
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(show_icon: bool, keep_playing_on_close: bool) -> MenuBarPrefs {
        MenuBarPrefs { show_icon, keep_playing_on_close }
    }

    fn track(title: &str, artist: &str) -> Track {
        Track { id: "ytm:1".into(), title: title.into(), artist: artist.into(), ..Default::default() }
    }

    #[test]
    fn the_line_joins_title_and_artist() {
        assert_eq!(now_line("Gimme Shelter", "The Rolling Stones"), "Gimme Shelter — The Rolling Stones");
        assert_eq!(now_line("  Solo título ", ""), "Solo título");
        assert_eq!(now_line("", "Alguien"), NOTHING_PLAYING);
    }

    #[test]
    fn a_long_title_gives_way_and_keeps_the_artist() {
        let title = "Una canción con un título larguísimo que no cabe en ningún menú razonable";
        let line = now_line(title, "Artista");
        assert!(line.chars().count() <= LINE_MAX_CHARS, "{line}");
        assert!(line.ends_with(" — Artista"), "{line}");
        assert!(line.contains('…'));
    }

    #[test]
    fn a_long_artist_is_cut_too_and_the_title_keeps_a_minimum() {
        let artist = "Orquesta Sinfónica Nacional de un País Muy Lejano";
        let line = now_line("Obertura", artist);
        assert!(line.starts_with("Obertura — "), "{line}");
        assert!(line.chars().count() <= LINE_MAX_CHARS, "{line}");
        let line = now_line(&"T".repeat(80), &"A".repeat(80));
        let (title, artist) = line.split_once(SEPARATOR).unwrap();
        assert!(title.chars().count() >= TITLE_MIN_CHARS);
        assert!(artist.chars().count() <= ARTIST_MAX_CHARS);
    }

    #[test]
    fn shorten_counts_characters_not_bytes() {
        assert_eq!(shorten("áéíóú", 5), "áéíóú");
        assert_eq!(shorten("áéíóúñ", 5), "áéíó…");
        assert_eq!(shorten("日本語のタイトル", 4), "日本語…");
    }

    #[test]
    fn without_a_song_the_menu_says_nothing_is_playing_and_only_the_basics_work() {
        let state = TrayState::of(None, false, true, true);
        assert_eq!(state.line, NOTHING_PLAYING);
        assert!(!state.enabled(TrayCommand::TogglePlay));
        assert!(!state.enabled(TrayCommand::Next));
        assert!(!state.enabled(TrayCommand::Previous));
        assert!(!state.enabled(TrayCommand::ToggleLike));
        assert!(state.enabled(TrayCommand::Show));
        assert!(state.enabled(TrayCommand::Preferences));
        assert!(state.enabled(TrayCommand::Quit));
        assert!(!state.liked);
    }

    #[test]
    fn with_a_song_the_transport_works_and_like_depends_on_the_source() {
        let song = track("Canción", "Artista");
        let state = TrayState::of(Some(&song), true, true, false);
        assert_eq!(state.line, "Canción — Artista");
        assert!(state.enabled(TrayCommand::TogglePlay));
        assert!(state.enabled(TrayCommand::Next));
        assert!(state.enabled(TrayCommand::Previous));
        assert!(state.enabled(TrayCommand::ToggleLike));
        let no_likes = TrayState::of(Some(&song), true, false, true);
        assert!(!no_likes.enabled(TrayCommand::ToggleLike));
        assert!(!no_likes.liked, "a song that cannot be liked is never shown as liked");
    }

    #[test]
    fn the_labels_name_what_the_press_does() {
        let song = track("Canción", "Artista");
        let playing = TrayState::of(Some(&song), true, true, true);
        assert_eq!(playing.toggle_label(), "Pausar");
        assert_eq!(playing.like_label(), "Quitar de Me gusta");
        let paused = TrayState::of(Some(&song), false, true, false);
        assert_eq!(paused.toggle_label(), "Reproducir");
        assert_eq!(paused.like_label(), "Me gusta");
    }

    #[test]
    fn every_command_survives_the_trip_through_its_tag() {
        for command in [
            TrayCommand::TogglePlay,
            TrayCommand::Next,
            TrayCommand::Previous,
            TrayCommand::ToggleLike,
            TrayCommand::Show,
            TrayCommand::Preferences,
            TrayCommand::Quit,
        ] {
            assert_eq!(TrayCommand::from_tag(command.tag()), Some(command));
        }
        assert_eq!(TrayCommand::from_tag(0), None);
        assert_eq!(TrayCommand::from_tag(99), None);
    }

    #[test]
    fn closing_hides_by_default_and_quits_when_the_user_says_so() {
        assert_eq!(close_action(MenuBarPrefs::default(), false), CloseAction::Hide);
        assert_eq!(close_action(MenuBarPrefs::default(), true), CloseAction::Hide);
        assert_eq!(close_action(prefs(true, false), true), CloseAction::Quit);
        assert_eq!(close_action(prefs(true, false), false), CloseAction::Quit);
    }

    #[test]
    fn without_the_menu_bar_item_closing_only_hides_while_music_plays() {
        assert_eq!(close_action(prefs(false, true), true), CloseAction::Hide);
        assert_eq!(close_action(prefs(false, true), false), CloseAction::Quit);
        assert_eq!(close_action(prefs(false, false), true), CloseAction::Quit);
    }

    #[test]
    fn the_preferences_read_field_by_field_and_default_to_on() {
        let read = |json: &str| MenuBarPrefs::from_value(&serde_json::from_str(json).unwrap());
        assert_eq!(read("{}"), MenuBarPrefs::default());
        assert_eq!(read("null"), MenuBarPrefs::default());
        assert_eq!(read("42"), MenuBarPrefs::default());
        assert_eq!(read(r#"{"show_icon": false}"#), prefs(false, true));
        assert_eq!(read(r#"{"keep_playing_on_close": false}"#), prefs(true, false));
        // A damaged field only loses itself.
        assert_eq!(read(r#"{"show_icon": "no", "keep_playing_on_close": false}"#), prefs(true, false));
    }
}
