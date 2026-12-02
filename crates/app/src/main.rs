//! Atic Play: a fast, comfortable desktop music player built with GPUI and gpui-m3.
//!
//! The shell owns the rail, the page, the queue sheet and the playing bar; all the state lives
//! in [`Model`].
//!
//! The account lives in the system keyring ([`account`]): the rail shows its photo, and the
//! Biblioteca page ([`library`]) shows Me gusta, listas, álbumes, artistas and historial. The
//! theme, the volume, where the window was and what was being listened to (the song, the queue,
//! the position, shuffle and repeat) are remembered in `settings.json` ([`settings`]),
//! the media panel of the system follows what plays ([`media_controls`]), and the keyboard is
//! [`shortcuts`] (Espacio, ← → for ±5 s, M, S, R, ⌘F/Ctrl+F, ⌘[ / Alt+←, ⌘← → / Ctrl+← →,
//! ⌘↑ ↓ / Ctrl+↑ ↓, ⌘L, ⌘/).
//!
//! `ATIC_PLAY_SOURCE=fake` swaps the YouTube Music client for a built-in catalog, so the app can
//! be opened and clicked without the network (or while `play-ytmusic` is still in progress).
//! `ATIC_PLAY_ANONYMOUS=1` starts the real client without the saved session, to look at the
//! signed-out UI without touching the account.
//!
//! For design reviews the window can also be opened straight into a state, with no clicks. All of
//! these are optional; the app behaves as usual when they are not set:
//!
//! - `ATIC_PLAY_THEME=light|dark` picks the starting colour scheme (`M3_MODE=dark` still works as
//!   a fallback). Without either, the theme saved in the settings file wins, and failing that the
//!   one Windows is using.
//! - `ATIC_PLAY_SIZE=<ancho>x<alto>` sets the starting window size, in logical pixels
//!   (`ATIC_PLAY_SIZE=800x600` for a small window; 360 px is the smallest side).
//! - `ATIC_PLAY_OPEN=<estado>` goes straight to one of these:
//!   - `home` (the default): the start page.
//!   - `library[:pestaña]`: Biblioteca, on Me gusta (the default), Listas, Álbumes, Artistas or
//!     Historial.
//!   - `search:<texto>`: Buscar, with the text already searched and the results showing.
//!   - `suggest:<texto>`: Buscar, with the text typed and the suggestion panel open.
//!   - `empty-search:<texto>`: a search that finds nothing, for the empty state.
//!   - `album`: the first album of the start page, or of the first song when it has none.
//!   - `artist`: the first artist of the start page, or of a search for the first song's artist.
//!   - `playlist`: the first playlist of the start page.
//!   - `now`: the first song of the start page (or of its first playlist), paused, with the
//!     "Reproduciendo" sheet open.
//!   - `lyrics`: like `now`, on the Letra tab.
//!   - `queue`: like `now`, paused, with the queue sheet open instead.
//!   - `sources`: the "Fuentes de música" sheet.
//!
//! `ATIC_PLAY_OPEN` never starts playback and leaves the volume alone: the states that need the
//! catalog wait for it in the background, so the window still opens right away.

mod account;
mod audio;
mod badge;
mod covers;
mod dev;
mod dialogs;
mod ellipsis;
mod eq;
mod icons;
mod library;
mod listen;
mod logging;
mod lyrics_view;
#[cfg(target_os = "macos")]
mod menus;
mod media_controls;
mod model;
mod motion;
mod output;
mod page;
mod playback;
mod player;
mod providers;
mod queue;
mod scope;
mod settings;
mod shortcuts;
mod sleep;
mod sources;
mod sources_ui;
mod tech;
mod tray;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyView, App, AppContext as _, Application, Bounds, Context, Entity, Focusable as _,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point, Render,
    StyleRefinement, Styled, Subscription, TitlebarOptions, Window, WindowAppearance, WindowBounds,
    WindowOptions, canvas, deferred, div, point, prelude::FluentBuilder as _, px, size,
};
use play_provider::ResolveCache;
use gpui_m3::{
    Icon, IconButton, MotionSettings, RailItem, Shape, ShapeName, Theme, ThemeReveal, Toast,
    Toolbar, ToolbarItem, motion::animate_f32, theme_reveal_at,
};

use covers::{ArtSize, CoverCache};
use icons::{AppAssets, icon};
use library::LibTab;
use media_controls::{MediaCommand, MediaControls, Now};
use model::{Model, ViewKind};
use page::Page;
use player::{MiniPlayer, NowPlaying};
use queue::QueuePanel;
use shortcuts::{
    CloseDialog, CycleRepeat, FocusSearch, GoBack, NextTrack, PreviousTrack, SEEK_STEP, SeekBack,
    SeekForward, ShowShortcuts, SpeedDown, SpeedUp, ToggleLike, ToggleMute, ToggleNow, TogglePlay,
    ToggleQueue, ToggleShuffle, VolumeDown, VolumeUp,
};
use play_provider::Track;

/// Height of the band under the page that holds the playing bar.
const BAND: f32 = 96.;

/// Switches the mode with the circular reveal growing from `origin`, and remembers the choice.
fn set_dark(
    model: &Entity<Model>,
    dark: bool,
    origin: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    settings::save_theme(dark);
    apply_dark(model, dark, origin, window, cx);
}

/// Switches the mode without touching the saved preference: this is what following the system
/// does, so the app does not stop following it after the first change.
fn apply_dark(
    model: &Entity<Model>,
    dark: bool,
    origin: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let scheme = model.update(cx, |model, cx| {
        model.set_dark(dark, cx);
        model.scheme()
    });
    if let Some(hwnd) = window_handle(window) {
        set_dark_titlebar(hwnd, dark);
    }
    theme_reveal_at(scheme, dark, origin, window, cx);
}

pub struct Shell {
    model: Entity<Model>,
    /// The covers, for the one the system media panel shows.
    covers: Entity<CoverCache>,
    page: Entity<Page>,
    queue: Entity<QueuePanel>,
    mini: Entity<MiniPlayer>,
    now: Entity<NowPlaying>,
    /// Center of the theme button, where the reveal starts.
    toggle_origin: Rc<Cell<Point<Pixels>>>,
    /// The system media panel (Windows).
    media: MediaControls,
    /// The item in the macOS menu bar, with the quick controls.
    #[cfg(target_os = "macos")]
    tray: tray::Tray,
    /// Last window bounds seen while drawing; the ticker saves them once they stop moving.
    bounds_seen: Rc<Cell<Option<[f32; 4]>>>,
    /// Whether the window is maximized/zoomed while those bounds were seen.
    bounds_maximized: Rc<Cell<bool>>,
    bounds_saved: Option<[f32; 4]>,
    bounds_stable: u32,
    /// `ATIC_PLAY_SIZE` owns the window while it is set: a design review does not overwrite what
    /// the user had.
    saves_window: bool,
    volume_saved: f32,
    /// The name field of "agregar a lista" takes the focus when that dialog opens.
    add_focus: bool,
    /// So does the cookie field of the account sheet.
    cookies_focus: bool,
    /// Keeps the theme in step with the system appearance while there is no saved preference.
    _appearance: Option<Subscription>,
}

impl Shell {
    fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let covers = model.read(cx).covers.clone();
        let clock = model.read(cx).clock.clone();
        let page = cx.new(|cx| Page::new(model.clone(), covers.clone(), cx));
        let queue = cx.new(|cx| QueuePanel::new(model.clone(), covers.clone(), cx));
        let mini = cx.new(|cx| MiniPlayer::new(model.clone(), clock.clone(), covers.clone(), cx));
        let now = cx.new(|cx| NowPlaying::new(model.clone(), clock.clone(), covers.clone(), cx));
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        let volume = model.read(cx).volume;
        let shell = Self {
            model: model.clone(),
            covers,
            page,
            queue,
            mini,
            now,
            toggle_origin: Rc::new(Cell::new(point(px(40.), px(600.)))),
            media: MediaControls::new(),
            #[cfg(target_os = "macos")]
            tray: tray::Tray::new(),
            bounds_seen: Rc::default(),
            bounds_maximized: Rc::default(),
            bounds_saved: None,
            bounds_stable: 0,
            saves_window: std::env::var("ATIC_PLAY_SIZE").is_err() && !dev::places_window(),
            volume_saved: volume,
            add_focus: false,
            cookies_focus: false,
            _appearance: None,
        };
        // The menu bar sends actions to whoever hears them: these open the two dialogs.
        #[cfg(target_os = "macos")]
        {
            let about = cx.entity().downgrade();
            App::on_action(cx, move |_: &crate::menus::About, cx| {
                about
                    .update(cx, |shell, cx| {
                        shell.model.update(cx, |model, cx| {
                            model.dialogs.about = true;
                            cx.notify();
                        });
                        cx.notify();
                    })
                    .ok();
            });
            let preferences = cx.entity().downgrade();
            App::on_action(cx, move |_: &crate::menus::Preferences, cx| {
                preferences
                    .update(cx, |shell, cx| {
                        shell.model.update(cx, |model, cx| model.open_preferences(cx));
                        cx.notify();
                    })
                    .ok();
            });
        }
        shell.start_ticking(cx);
        shell
    }

    /// Moves the clock and reacts to the engine, a little more than ten times a second.
    fn start_ticking(&self, cx: &mut Context<Self>) {
        let model = self.model.clone();
        let shell = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let alive = cx
                    .update(|cx| model.update(cx, |model, cx| model.tick(cx)))
                    .is_ok();
                if !alive {
                    break;
                }
                let alive = cx
                    .update(|cx| shell.update(cx, |shell, cx| shell.tick_extras(cx)))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// The slow bookkeeping of the tick: the media panel, the session, and the preferences.
    fn tick_extras(&mut self, cx: &mut Context<Self>) {
        // Buttons of the media panel and the media keys of the keyboard and the headset.
        let commands = self.media.drain();
        let seeked = commands
            .iter()
            .any(|command| matches!(command, MediaCommand::Seek(_)));
        if !commands.is_empty() {
            self.model.update(cx, |model, cx| {
                for command in commands {
                    match command {
                        MediaCommand::Play => {
                            if !model.playing {
                                model.toggle_play(cx);
                            }
                        }
                        MediaCommand::Pause | MediaCommand::Stop => {
                            if model.playing {
                                model.toggle_play(cx);
                            }
                        }
                        MediaCommand::Toggle => model.toggle_play(cx),
                        MediaCommand::Next => model.next(cx),
                        MediaCommand::Previous => model.previous(cx),
                        MediaCommand::Seek(position) => model.seek(position.as_secs_f32(), cx),
                    }
                }
            });
        }

        // A session that died under us flips the app back to the public catalog.
        let model = self.model.clone();
        model.update(cx, |model, cx| model.check_session(cx));

        // The panel's timeline is interpolating: after a jump it has to be told where we are.
        if seeked {
            self.media.invalidate();
        }

        // What the system panel shows. It follows the song, the state and (slowly) the position.
        let mut now = {
            let model = self.model.read(cx);
            let (position, duration) = {
                let clock = model.clock.read(cx);
                (clock.position, clock.duration)
            };
            Now::of(
                model.current.as_ref(),
                model.playing,
                Duration::from_secs_f32(position.max(0.)),
                Duration::from_secs_f32(duration.max(0.)),
            )
        };
        // The panel wants the cover as a file: the big one is downloaded even when the sheet that
        // shows it is closed, and the file is handed over once it is there.
        if let Some(url) = now.thumbnail.as_deref() {
            self.covers.update(cx, |covers, cx| {
                covers.image_size(Some(url), ArtSize::Large, cx);
            });
        }
        now.artwork = self.covers.read(cx).artwork(now.thumbnail.as_deref());
        self.media.update(&now);
        #[cfg(target_os = "macos")]
        self.tick_tray(&now, cx);

        // The volume: written once it settled, not on every pixel of the drag.
        let volume = self.model.read(cx).volume;
        if (volume - self.volume_saved).abs() >= 1. {
            self.volume_saved = volume;
            settings::save_volume(volume);
        }

        // The window: written once it stopped moving (see `Render`).
        let seen = self.bounds_seen.get();
        if seen != self.bounds_saved {
            self.bounds_stable += 1;
            if self.bounds_stable >= 20 {
                self.bounds_saved = seen;
                self.bounds_stable = 0;
                if let Some([x, y, width, height]) = seen
                    && self.saves_window
                {
                    settings::save_window(settings::WindowPrefs {
                        x,
                        y,
                        width,
                        height,
                        maximized: self.bounds_maximized.get(),
                    });
                }
            }
        } else {
            self.bounds_stable = 0;
        }
    }

    /// The menu bar item: runs what was pressed in its menu, then shows what plays. It goes on
    /// while the window is hidden, which is when the item is the way to the app.
    #[cfg(target_os = "macos")]
    fn tick_tray(&mut self, now: &Now, cx: &mut Context<Self>) {
        use tray::TrayCommand;

        for command in self.tray.drain() {
            match command {
                TrayCommand::TogglePlay => self.model.update(cx, |model, cx| model.toggle_play(cx)),
                TrayCommand::Next => self.model.update(cx, |model, cx| model.next(cx)),
                TrayCommand::Previous => self.model.update(cx, |model, cx| model.previous(cx)),
                TrayCommand::ToggleLike => {
                    self.model.update(cx, |model, cx| model.toggle_like_current(cx));
                }
                TrayCommand::Show => tray::show_window(cx),
                TrayCommand::Preferences => {
                    tray::show_window(cx);
                    self.model.update(cx, |model, cx| model.open_preferences(cx));
                }
                TrayCommand::Quit => cx.quit(),
            }
        }

        let (can_like, liked) = {
            let model = self.model.read(cx);
            match model.current.as_ref() {
                Some(track) => (
                    model.write_support(&track.id) == library::Support::Yes,
                    model.is_liked(&track.id),
                ),
                None => (false, false),
            }
        };
        let state = tray::TrayState::of(
            self.model.read(cx).current.as_ref(),
            now.playing,
            can_like,
            liked,
        );
        self.tray.sync(settings::menu_bar().show_icon, &state);
    }

    /// Connects the system media panel to the window, once it exists.
    fn attach_media(&mut self, hwnd: isize) {
        self.media.attach(hwnd);
        self.media.invalidate();
        log::info!(
            "media panel: {}",
            if self.media.attached() { "on" } else { "off" }
        );
    }

    /// Follows the system appearance, while the theme is not the user's choice.
    fn follow_system(&mut self, dark: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.read(cx).dark == dark {
            return;
        }
        let origin = point(
            window.viewport_size().width / 2.,
            window.viewport_size().height / 2.,
        );
        apply_dark(&self.model.clone(), dark, origin, window, cx);
    }

    /// `ATIC_PLAY_OPEN`: walks to a state once the data it needs has arrived, without a click.
    fn apply_open(&self, open: dev::Open, cx: &mut Context<Self>) {
        if open == dev::Open::Home {
            return;
        }
        let (model, page, now) = (self.model.clone(), self.page.clone(), self.now.clone());
        let queue_sheet = open == dev::Open::Queue;
        let lyrics_tab = open == dev::Open::Lyrics;
        let wanted = format!("{open:?}");
        cx.spawn(async move |_, cx| match open {
            dev::Open::Home => {}
            dev::Open::About => {
                let _ = model.update(cx, |model, cx| {
                    model.dialogs.about = true;
                    cx.notify();
                });
            }
            dev::Open::Preferences => {
                let _ = model.update(cx, |model, cx| model.open_preferences(cx));
            }
            dev::Open::Eq => {
                let _ = model.update(cx, |model, cx| {
                    model.dialogs.eq_open = true;
                    cx.notify();
                });
            }
            dev::Open::Sources => {
                let _ = model.update(cx, |model, cx| model.open_sources(cx));
            }
            dev::Open::Library(tab) => {
                // With a session the library loads on its own; the wait is only for the account.
                wait_for(&model, cx, 10, |model| model.account.signed_in).await;
                let _ = model.update(cx, |model, cx| model.open_library(tab, cx));
                wait_for(&model, cx, 30, Model::library_settled).await;
            }
            dev::Open::Search(text) => {
                let _ = page.update(cx, |page, cx| page.preset_search(text, false, cx));
            }
            dev::Open::Suggest(text) => {
                let _ = page.update(cx, |page, cx| page.preset_search(text, true, cx));
            }
            dev::Open::EmptySearch(text) => {
                let _ = page.update(cx, |page, cx| page.preset_search(text, false, cx));
            }
            dev::Open::Album => {
                if !wait_for_home(&model, cx).await {
                    log::warn!("open {wanted}: the start page did not load");
                    return;
                }
                let from_home = model
                    .update(cx, |model, _| model.first_home_album())
                    .unwrap_or(None);
                let id = if let Some(album) = from_home {
                    Some(album.id)
                } else {
                    // The shelves had no albums: the first song's album is the next best.
                    let Some(track) = seed_track(&model, cx).await else {
                        log::warn!("open {wanted}: no song to name an album");
                        return;
                    };
                    if track.album_id.is_some() {
                        track.album_id
                    } else {
                        let text = track.album.unwrap_or(track.artist);
                        if !search_for(&model, &text, cx).await {
                            log::warn!("open {wanted}: the album search did not come back");
                            return;
                        }
                        model
                            .update(cx, |model, _| model.first_search_album())
                            .unwrap_or(None)
                            .map(|album| album.id)
                    }
                };
                let Some(id) = id else {
                    log::warn!("open {wanted}: no album to open");
                    return;
                };
                let _ = model.update(cx, |model, cx| model.open_album(id, cx));
                wait_for(&model, cx, 30, Model::view_settled).await;
            }
            dev::Open::Artist => {
                if !wait_for_home(&model, cx).await {
                    log::warn!("open {wanted}: the start page did not load");
                    return;
                }
                let from_home = model
                    .update(cx, |model, _| model.first_home_artist())
                    .unwrap_or(None);
                let id = if let Some(artist) = from_home {
                    Some(artist.id)
                } else {
                    // The shelves had no artists: a search for the first song's artist.
                    let Some(track) = seed_track(&model, cx).await else {
                        log::warn!("open {wanted}: no song to name an artist");
                        return;
                    };
                    if track.artist.trim().is_empty() {
                        None
                    } else if !search_for(&model, &track.artist, cx).await {
                        log::warn!("open {wanted}: the artist search did not come back");
                        return;
                    } else {
                        model
                            .update(cx, |model, _| model.first_search_artist())
                            .unwrap_or(None)
                            .map(|artist| artist.id)
                    }
                };
                let Some(id) = id else {
                    log::warn!("open {wanted}: no artist to open");
                    return;
                };
                let _ = model.update(cx, |model, cx| model.open_artist(id, cx));
                wait_for(&model, cx, 30, Model::view_settled).await;
            }
            dev::Open::Playlist => {
                if !wait_for_home(&model, cx).await {
                    log::warn!("open {wanted}: the start page did not load");
                    return;
                }
                let Some(playlist) = model
                    .update(cx, |model, _| model.first_home_playlist())
                    .unwrap_or(None)
                else {
                    log::warn!("open {wanted}: the start page has no playlists");
                    return;
                };
                let _ = model.update(cx, |model, cx| {
                    model.open_playlist(playlist.id, playlist.title, cx)
                });
                wait_for(&model, cx, 30, Model::view_settled).await;
            }
            dev::Open::Now | dev::Open::Lyrics | dev::Open::Queue => {
                if !wait_for_home(&model, cx).await {
                    log::warn!("open {wanted}: the start page did not load");
                    return;
                }
                let Some(track) = seed_track(&model, cx).await else {
                    log::warn!("open {wanted}: the start page has no songs");
                    return;
                };
                let _ = model.update(cx, |model, cx| {
                    model.open_paused(track, cx);
                    model.now_open = !queue_sheet;
                    model.queue_open = queue_sheet;
                    cx.notify();
                });
                if lyrics_tab {
                    let _ = now.update(cx, |now, cx| now.show_lyrics(cx));
                    if let Some(demo) = dev::lyrics_demo() {
                        let _ = model.update(cx, |model, cx| model.start_lyrics_demo(demo, cx));
                    }
                }
                if dev::auto_play() {
                    let _ = model.update(cx, |model, cx| model.toggle_play(cx));
                }
                // The queue comes from the radio: wait for it so the sheet is not empty.
                if !wait_for(&model, cx, 15, |model| !model.queue.is_empty()).await {
                    log::warn!("open {wanted}: the radio queue is still empty");
                }
            }
        })
        .detach();
    }

    fn rail(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = *Theme::of(cx);
        let (kind, dark, has_library) = {
            let model = self.model.read(cx);
            (model.view.kind(), model.dark, model.library_available())
        };
        let model = self.model.clone();
        let page = self.page.clone();

        let logo = div().pt(px(20.)).pb(px(12.)).child(
            Shape::new(ShapeName::Cookie9)
                .size(px(44.))
                .color(s.primary)
                .child(Icon::new(icon("music")).size(px(22.)).color(s.on_primary)),
        );
        let home = RailItem::new("rail-home", icon("home"), "Inicio")
            .selected(kind == ViewKind::Home)
            .on_click({
                let model = model.clone();
                let page = page.clone();
                move |_, _, cx| {
                    model.update(cx, |model, cx| model.go_home(cx));
                    page.update(cx, |page, cx| page.scroll_top(cx));
                }
            });
        let search = RailItem::new("rail-search", "search", "Buscar")
            .selected(kind == ViewKind::Search)
            .on_click({
                let page = page.clone();
                move |_, window, cx| {
                    page.update(cx, |page, cx| page.open_search(window, cx));
                }
            });
        // The library is the music a provider keeps for the user: an account's, a server's or a
        // folder's. Without any of them there is nothing to show.
        let library = has_library.then(|| {
            let model = model.clone();
            let page = page.clone();
            RailItem::new("rail-library", icon("library"), "Biblioteca")
                .selected(kind == ViewKind::Library)
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| model.open_library(LibTab::Liked, cx));
                    page.update(cx, |page, cx| page.scroll_top(cx));
                })
        });

        let origin = self.toggle_origin.clone();
        let toggle = div()
            .relative()
            .child(
                IconButton::new("rail-theme", if dark { "sun" } else { "moon" })
                    .tonal()
                    .size(px(44.))
                    .tooltip(if dark { "Tema claro" } else { "Tema oscuro" })
                    .on_click({
                        let model = model.clone();
                        move |_, window, cx| {
                            let origin = window.mouse_position();
                            set_dark(&model, !dark, origin, window, cx);
                        }
                    }),
            )
            .child(
                canvas(
                    move |bounds, _, _| origin.set(bounds.center()),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            );

        let avatar = account::rail_button(&model, window, cx);

        div()
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .w(px(80.))
            .h_full()
            .child(logo)
            .child(home)
            .child(search)
            .children(library)
            .child(div().flex_1())
            .child(avatar)
            .child(toggle)
            .child(div().flex_none().w_full().h(px(BAND)))
    }

    fn bottom_band(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (queue_open, now_open) = {
            let model = self.model.read(cx);
            (model.queue_open, model.now_open)
        };
        let model = self.model.clone();
        let toolbar = Toolbar::floating()
            .item(
                ToolbarItem::new("tool-queue", icon("queue"))
                    .selected(queue_open)
                    .tooltip("Cola")
                    .on_click(model::click(&model, |model, cx| {
                        model.queue_open = !model.queue_open;
                        cx.notify();
                    })),
            )
            .item(
                ToolbarItem::new("tool-now", icon("lyrics"))
                    .selected(now_open)
                    .tooltip("Reproduciendo y letra")
                    .on_click(model::click(&model, |model, cx| {
                        model.now_open = true;
                        cx.notify();
                    })),
            );
        div()
            .flex()
            .flex_none()
            .items_start()
            .gap(px(12.))
            .w_full()
            .h(px(BAND))
            .pt(px(8.))
            .pr(px(16.))
            .child(div().flex_1().min_w_0().child(self.mini.clone()))
            .child(div().mt(px(4.)).child(toolbar))
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        gpui_m3::motion::clock(cx);
        // What the window is doing right now, for the settings file (saved by the ticker).
        let bounds = window.bounds();
        self.bounds_seen.set(Some([
            bounds.origin.x.into(),
            bounds.origin.y.into(),
            bounds.size.width.into(),
            bounds.size.height.into(),
        ]));
        self.bounds_maximized
            .set(matches!(window.window_bounds(), WindowBounds::Maximized(_)));

        let s = *Theme::of(cx);
        let (queue_open, now_open, toast, toast_relogin) = {
            let model = self.model.read(cx);
            (
                model.queue_open,
                model.now_open,
                model.toast.clone(),
                model.toast_relogin,
            )
        };
        let model = self.model.clone();

        let width = animate_f32(
            "queue-width",
            crate::motion::CALM,
            if queue_open { queue::WIDTH + 8. } else { 0. },
            window,
            cx,
        )
        .max(0.);
        let page = div().relative().flex_1().min_w_0().h_full().child(
            div().absolute().top_0().left_0().size_full().child(
                AnyView::from(self.page.clone()).cached(StyleRefinement::default().size_full()),
            ),
        );
        let sheet = div()
            .flex_none()
            .w(px(width))
            .h_full()
            .overflow_hidden()
            .child(
                div()
                    .w(px(queue::WIDTH + 8.))
                    .h_full()
                    .pr(px(8.))
                    .pb(px(8.))
                    .child(
                        AnyView::from(self.queue.clone())
                            .cached(StyleRefinement::default().size_full()),
                    ),
            );

        // The sheet leaves at the same calm pace it arrives with; `presence` alone closes in
        // about 150 ms.
        let now_calm = animate_f32(
            "now-calm",
            crate::motion::CALM,
            if now_open { 1. } else { 0. },
            window,
            cx,
        );
        let now_p = (now_open || now_calm > 0.01).then_some(now_calm.clamp(0., 1.));
        let close_now = model::click(&model, |model, cx| {
            model.now_open = false;
            cx.notify();
        });
        // Any press outside the search itself puts the suggestion list away. The search block
        // stops the event, so it never gets here.
        let dismiss_suggestions = {
            let model = model.clone();
            move |_: &gpui::MouseDownEvent, _: &mut Window, cx: &mut App| {
                model.update(cx, |model, cx| model.close_suggestions(cx));
            }
        };

        // ------------------------------------------------------------ keyboard
        let key_page = self.page.clone();
        let key_model = self.model.clone();
        let key_model2 = self.model.clone();
        let key_model3 = self.model.clone();
        let key_model4 = self.model.clone();
        let key_model5 = self.model.clone();
        let key_model6 = self.model.clone();
        let key_model7 = self.model.clone();
        let key_model8 = self.model.clone();
        let key_model9 = self.model.clone();
        let key_model10 = self.model.clone();
        let key_model11 = self.model.clone();

        let banner = account::banner(&model, &s, cx);
        // The dialog asks for a list name: the field gets the focus, so you can type right away.
        let (add_open, add_field) = {
            let model = self.model.read(cx);
            (model.dialogs.add.is_some(), model.dialogs.text.clone())
        };
        if add_open && !self.add_focus {
            window.focus(&add_field.read(cx).focus_handle(cx));
            self.add_focus = true;
        } else if !add_open {
            self.add_focus = false;
        }

        // The same for the cookies pasted by hand: the field is ready to receive the paste.
        let (paste_open, cookies_field) = {
            let model = self.model.read(cx);
            (
                model.account.menu_open && model.account.paste_open,
                model.dialogs.cookies.clone(),
            )
        };
        if paste_open && !self.cookies_focus {
            window.focus(&cookies_field.read(cx).focus_handle(cx));
            self.cookies_focus = true;
        } else if !paste_open {
            self.cookies_focus = false;
        }

        let account_dialog = account::dialog(&model, cx);
        let dialog = dialogs::render(&model, f32::from(window.viewport_size().height), window, cx);

        div()
            .id("shell")
            .relative()
            .size_full()
            .flex()
            .bg(s.surface)
            .text_color(s.on_surface)
            .font_family(gpui_m3::theme::FONT_FAMILY)
            .key_context(shortcuts::CONTEXT)
            // ------------------------------------------------------------ shortcuts
            .on_action(cx.listener(move |_, _: &TogglePlay, _, cx| {
                key_model.update(cx, |model, cx| model.toggle_play(cx));
            }))
            .on_action(cx.listener(move |_, _: &FocusSearch, window, cx| {
                key_page.update(cx, |page, cx| page.open_search(window, cx));
            }))
            .on_action(cx.listener(move |_, _: &GoBack, _, cx| {
                key_model2.update(cx, |model, cx| model.go_back(cx));
            }))
            .on_action(cx.listener(move |_, _: &NextTrack, _, cx| {
                key_model3.update(cx, |model, cx| model.next(cx));
            }))
            .on_action(cx.listener(move |_, _: &PreviousTrack, _, cx| {
                key_model4.update(cx, |model, cx| model.previous(cx));
            }))
            .on_action(cx.listener(move |_, _: &VolumeUp, _, cx| {
                key_model5.update(cx, |model, cx| {
                    let volume = (model.volume + 5.).min(100.);
                    model.set_volume(volume, cx);
                });
            }))
            .on_action(cx.listener(move |_, _: &VolumeDown, _, cx| {
                key_model6.update(cx, |model, cx| {
                    let volume = (model.volume - 5.).max(0.);
                    model.set_volume(volume, cx);
                });
            }))
            .on_action(cx.listener(move |_, _: &ToggleLike, _, cx| {
                key_model7.update(cx, |model, cx| model.toggle_like_current(cx));
            }))
            .on_action(cx.listener(move |_, _: &ToggleQueue, _, cx| {
                key_model10.update(cx, |model, cx| {
                    model.queue_open = !model.queue_open;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(move |_, _: &ToggleNow, _, cx| {
                key_model11.update(cx, |model, cx| {
                    model.now_open = !model.now_open;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(move |_, _: &SeekBack, _, cx| {
                key_model9.update(cx, |model, cx| model.seek_by(-SEEK_STEP, cx));
            }))
            .on_action(cx.listener(move |shell, _: &SeekForward, _, cx| {
                shell
                    .model
                    .update(cx, |model, cx| model.seek_by(SEEK_STEP, cx));
            }))
            .on_action(cx.listener(move |shell, _: &ToggleMute, _, cx| {
                shell.model.update(cx, |model, cx| {
                    model.toggle_mute(cx);
                    let note = if model.volume > 0. { "Sonido activado" } else { "Sin sonido" };
                    model.say(note, cx);
                });
            }))
            .on_action(cx.listener(move |shell, _: &ToggleShuffle, _, cx| {
                shell.model.update(cx, |model, cx| {
                    model.toggle_shuffle(cx);
                    let note = if model.shuffle { "Aleatorio activado" } else { "Aleatorio desactivado" };
                    model.say(note, cx);
                });
            }))
            .on_action(cx.listener(move |shell, _: &SpeedUp, _, cx| {
                shell.model.update(cx, |model, cx| {
                    model.step_speed(true, cx);
                    model.say(format!("Velocidad {}", crate::playback::speed_label(model.speed)), cx);
                });
            }))
            .on_action(cx.listener(move |shell, _: &SpeedDown, _, cx| {
                shell.model.update(cx, |model, cx| {
                    model.step_speed(false, cx);
                    model.say(format!("Velocidad {}", crate::playback::speed_label(model.speed)), cx);
                });
            }))
            .on_action(cx.listener(move |shell, _: &CycleRepeat, _, cx| {
                shell.model.update(cx, |model, cx| {
                    model.cycle_repeat(cx);
                    let note = match model.repeat {
                        model::RepeatMode::Off => "Repetir: no",
                        model::RepeatMode::All => "Repetir: toda la lista",
                        model::RepeatMode::One => "Repetir: esta canción",
                    };
                    model.say(note, cx);
                });
            }))
            .on_action(cx.listener(move |shell, _: &CloseDialog, _, cx| {
                // The account sheet is the topmost thing: Escape puts it away first.
                if shell.model.read(cx).account.menu_open {
                    shell
                        .model
                        .update(cx, |model, cx| model.close_account_sheet(cx));
                    return;
                }
                // The sources sheet comes next: Escape leaves the form first, then the sheet.
                if shell.model.read(cx).sources.open {
                    shell.model.update(cx, |model, cx| {
                        if model.sources.screen == sources_ui::Screen::Form {
                            model.close_form(cx);
                        } else {
                            model.close_sources(cx);
                        }
                    });
                    return;
                }
                let open = {
                    let model = shell.model.read(cx);
                    model.dialogs.about
                        || model.dialogs.preferences
                        || model.dialogs.eq_open
                        || model.dialogs.shortcuts
                        || model.dialogs.song.is_some()
                        || model.dialogs.add.is_some()
                        || model.dialogs.not_found.is_some()
                };
                if open {
                    shell
                        .model
                        .update(cx, |model, cx| model.dialogs.close(cx));
                    return;
                }
                let (queue, now, open_sheet) = {
                    let model = shell.model.read(cx);
                    (model.queue_open, model.now_open, model.queue_open || model.now_open)
                };
                let _ = (queue, now);
                if open_sheet {
                    shell.model.update(cx, |model, cx| {
                        model.queue_open = false;
                        model.now_open = false;
                        cx.notify();
                    });
                }
            }))
            .on_action(cx.listener(move |_, _: &ShowShortcuts, _, cx| {
                key_model8.update(cx, |model, cx| {
                    model.dialogs.shortcuts = true;
                    cx.notify();
                });
            }))
            .on_mouse_down(MouseButton::Left, dismiss_suggestions)
            .child(self.rail(window, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(div().flex_1().min_h_0().flex().child(page).child(sheet))
                    .child(self.bottom_band(cx)),
            )
            .when_some(banner, |d, banner| {
                d.child(
                    div()
                        .absolute()
                        .top(px(6.))
                        .left(px(80.))
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(banner),
                )
            })
            .when_some(now_p, |d, p| {
                d.child(
                    gpui_m3::BottomSheet::modal("now-sheet")
                        .spring(crate::motion::CALM)
                        .max_width(px(1000.))
                        .padding(px(24.))
                        .exit(p)
                        .on_dismiss(close_now)
                        .child(self.now.clone()),
                )
            })
            .when_some(toast, |d, (text, generation)| {
                // In the overlay, above the sheets (which paint at priority 1): the "Reproduciendo"
                // sheet used to cover it. The width is capped so a long text wraps instead of
                // stretching across the window.
                let model = model.clone();
                let mut toast = Toast::new(("toast", generation), text);
                if toast_relogin {
                    toast = toast.action("Iniciar sesión de nuevo", move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.account.menu_open = true;
                            cx.notify();
                        });
                    });
                }
                d.child(
                    deferred(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom(px(BAND + 8.))
                            .flex()
                            .justify_center()
                            .px(px(16.))
                            .child(div().w_full().max_w(px(560.)).child(toast)),
                    )
                    .with_priority(2),
                )
            })
            .when_some(account_dialog, |d, dialog| d.child(dialog))
            .when_some(dialog, |d, dialog| d.child(dialog))
            .child(ThemeReveal::new())
    }
}

/// Waits until the shelves are in, keeping the UI alive while they load.
async fn wait_for_home(model: &Entity<Model>, cx: &mut gpui::AsyncApp) -> bool {
    wait_for(model, cx, 30, Model::home_settled).await
}

/// The first song the start page can offer: a song card, or else the first song of the first
/// playlist (the real start page is all playlists for now).
async fn seed_track(model: &Entity<Model>, cx: &mut gpui::AsyncApp) -> Option<Track> {
    // For a design review of a specific song: search it and take its first result.
    if let Some(query) = dev::seed() {
        if search_for(model, &query, cx).await {
            if let Some(track) = model
                .update(cx, |model, _| model.first_search_song())
                .unwrap_or(None)
            {
                return Some(track);
            }
            log::warn!("seed «{query}»: the search found no songs");
        } else {
            log::warn!("seed «{query}»: the search did not finish in time");
        }
        return None;
    }
    if let Some(track) = model
        .update(cx, |model, _| model.first_home_song())
        .unwrap_or(None)
    {
        return Some(track);
    }
    let playlist = model
        .update(cx, |model, _| model.first_home_playlist())
        .unwrap_or(None)?;
    let hub = model.update(cx, |model, _| model.hub.clone()).ok()?;
    let list = cx
        .background_spawn(async move { hub.playlist(&playlist.id) })
        .await;
    let list = match list {
        Ok(list) => list,
        Err(err) => {
            log::warn!("seed from «{}» failed: {err}", playlist.title);
            return None;
        }
    };
    log::info!("seeded from the playlist «{}»", playlist.title);
    list.into_iter().next()
}

/// Searches `text` like pressing Enter, then waits for the results. `false` when they do not
/// come back in time.
async fn search_for(model: &Entity<Model>, text: &str, cx: &mut gpui::AsyncApp) -> bool {
    let text = text.trim().to_string();
    if text.is_empty() {
        return false;
    }
    let _ = model.update(cx, |model, cx| model.submit_query(text, cx));
    wait_for(model, cx, 30, Model::search_settled).await
}

/// Polls `check` every 50 ms, for up to `seconds`, and tells whether it ever held.
async fn wait_for(
    model: &Entity<Model>,
    cx: &mut gpui::AsyncApp,
    seconds: u64,
    check: impl Fn(&Model) -> bool,
) -> bool {
    for _ in 0..seconds * 20 {
        if model.update(cx, |model, _| check(model)).unwrap_or(false) {
            return true;
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
    false
}

fn main() {
    let log_file = logging::init();
    log::info!(
        "atic-play {} starting on {} {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    match &log_file {
        Some(path) => log::info!("log file: {}", path.display()),
        None => log::warn!("could not open the log file: logging to stderr only"),
    }
    match settings::path().exists() {
        true => log::info!("settings: {}", settings::path().display()),
        false => log::info!("settings: none yet at {}", settings::path().display()),
    }
    let application = Application::new().with_assets(AppAssets);
    // A click on the Dock icon (or opening the app again) brings the hidden window back.
    #[cfg(target_os = "macos")]
    application.on_reopen(tray::show_window);
    application
        .run(|cx: &mut App| {
            gpui_m3::init(cx);
            // Windows' "Animation effects" is the app's motion switch; M3_REDUCED=1 forces it on.
            let reduced = settings::reduced_motion();
            let slow = dev::slow_motion();
            if reduced {
                log::info!("motion: reduced");
            }
            if reduced || slow.is_some() {
                cx.set_global(MotionSettings {
                    time_scale: slow.unwrap_or(1.),
                    reduced,
                });
            }
            shortcuts::install(cx);
        #[cfg(target_os = "macos")]
        menus::init(cx);
            set_app_icon();
            let hub = providers::hub_from_env();
            let names: Vec<String> = hub.infos().into_iter().map(|info| info.name).collect();
            log::info!("music sources: {}", names.join(", "));
            let prefs = settings::music();
            let resolve_cache = Arc::new(ResolveCache::with_matches(settings::load_matches()));
            // The window: what was saved, or ATIC_PLAY_SIZE for a design review, or the default.
            let (window_size, min_size) = match dev::size() {
                Some((width, height)) => (
                    size(px(width), px(height)),
                    size(px(width.min(980.)), px(height.min(640.))),
                ),
                None => (size(px(1280.), px(800.)), size(px(980.), px(640.))),
            };
            // A review (or ATIC_PLAY_DISPLAY) puts the window in the middle of the monitor it
            // picks, apart from what the user saved; a normal launch is as it always was.
            let review_display = dev::places_window().then(|| {
                let displays = cx.displays();
                let index = dev::pick_display(displays.len(), dev::display_choice(), dev::review_mode());
                displays.get(index).map(|display| (display.id(), display.bounds()))
            });
            let saved = if review_display.is_some() {
                None
            } else {
                settings::window()
            };
            let (display_id, bounds) = match (review_display.flatten(), saved, dev::size()) {
                (Some((id, area)), _, Some((width, height))) => {
                    (Some(id), dev::centered_in(area, size(px(width), px(height))))
                }
                (Some((id, area)), _, None) => (Some(id), dev::centered_in(area, window_size)),
                (None, _, Some((width, height))) => (
                    None,
                    Bounds::centered(None, size(px(width), px(height)), cx),
                ),
                (None, Some(saved), None) => (
                    None,
                    Bounds::new(
                        point(px(saved.x), px(saved.y)),
                        size(px(saved.width), px(saved.height)),
                    ),
                ),
                (None, None, None) => (None, Bounds::centered(None, window_size, cx)),
            };
            let window_bounds = match saved {
                Some(saved) if saved.maximized && dev::size().is_none() => {
                    WindowBounds::Maximized(bounds)
                }
                _ => WindowBounds::Windowed(bounds),
            };
            let volume = settings::volume();
            let handle = match cx.open_window(
                WindowOptions {
                    window_bounds: Some(window_bounds),
                    display_id,
                    titlebar: Some(TitlebarOptions {
                        title: Some("Atic Play".into()),
                        ..Default::default()
                    }),
                    app_id: Some("atic-play".into()),
                    window_min_size: Some(min_size),
                    ..Default::default()
                },
                move |window, cx| {
                        // The theme follows Windows until the user picks one.
                        let system_dark = matches!(
                            window.appearance(),
                            WindowAppearance::Dark | WindowAppearance::VibrantDark
                        );
                        dev::set_system_dark(system_dark);
                        let model = cx.new(|cx| Model::new(hub, prefs, resolve_cache, cx));
                        if let Some(volume) = volume {
                            model.update(cx, |model, cx| model.set_volume(volume, cx));
                        }
                        let dark = model.read(cx).dark;
                        Theme::set_scheme(model.read(cx).scheme(), dark, cx);
                        // The red button hides the window instead of cutting the music.
                        #[cfg(target_os = "macos")]
                        tray::guard_close(window, &model, cx);
                        let shell = cx.new(|cx| Shell::new(model, cx));
                        // The media panel belongs to the window: it is attached as soon as there is
                        // one, and from then on the media keys and the panel drive the app.
                        if let Some(hwnd) = window_handle(window) {
                            shell.update(cx, |shell, _| shell.attach_media(hwnd));
                            set_dark_titlebar(hwnd, dark);
                        }
                        // macOS has no window handle to hand over: the media panel is the app's.
                        #[cfg(target_os = "macos")]
                        shell.update(cx, |shell, _| shell.attach_media(0));
                        // Windows changes its mind about light and dark while the app is open.
                        let weak = shell.downgrade();
                        let appearance = window.observe_window_appearance(move |window, cx| {
                            let dark = matches!(
                                window.appearance(),
                                WindowAppearance::Dark | WindowAppearance::VibrantDark
                            );
                            dev::set_system_dark(dark);
                            if dev::theme_follows_system() {
                                weak.update(cx, |shell, cx| shell.follow_system(dark, window, cx))
                                    .ok();
                            }
                        });
                        shell.update(cx, |shell, _| shell._appearance = Some(appearance));
                        shell.update(cx, |shell, cx| shell.apply_open(dev::open(), cx));
                        shell
                    },
                ) {
                    Ok(handle) => handle,
                    Err(err) => {
                        log::error!("could not open the window: {err}");
                        cx.quit();
                        return;
                    }
                };
            if let Err(err) = handle.update(cx, |_, window, cx| {
                set_window_icon(window);
                cx.activate(true);
            }) {
                log::error!("the window closed while opening: {err}");
            }

            // One window: when it really closes (the red button only hides it while the app is
            // meant to stay) there is nothing left to show, so the app goes with it.
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
}

/// The raw window handle, for the icon, the title bar colour and the media panel.
#[cfg(target_os = "windows")]
fn window_handle(window: &Window) -> Option<isize> {
    use raw_window_handle::RawWindowHandle;
    let handle = raw_window_handle::HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as isize),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
fn window_handle(_window: &Window) -> Option<isize> {
    None
}

/// Puts our icon in the title bar and the taskbar. GPUI 0.2 has no API for it, so this goes to
/// the Windows message loop directly.
#[cfg(target_os = "windows")]
fn set_window_icon(window: &Window) {
    use raw_window_handle::RawWindowHandle;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, ICON_BIG, ICON_SMALL, LR_DEFAULTCOLOR, SendMessageW, WM_SETICON,
    };

    const ICON: &[u8] = include_bytes!("../assets/brand/atic-play.ico");

    let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as *mut core::ffi::c_void;
    let Some((offset, size)) = largest_icon(ICON) else {
        return;
    };
    let data = &ICON[offset..offset + size];
    let hicon = unsafe {
        CreateIconFromResourceEx(
            data.as_ptr(),
            size as u32,
            1,
            0x0003_0000,
            0,
            0,
            LR_DEFAULTCOLOR,
        )
    };
    if hicon.is_null() {
        return;
    }
    unsafe {
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, hicon as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, hicon as isize);
    }
}

#[cfg(not(target_os = "windows"))]
fn set_window_icon(_window: &Window) {}

/// The icon in the Dock while the app runs outside a bundle (`cargo run`, a script): the bundle
/// takes it from its `Info.plist` instead.
#[cfg(target_os = "macos")]
fn set_app_icon() {
    use objc2::{AnyThread as _, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let bytes = include_bytes!("../assets/brand/atic-play.png");
    // SAFETY: the AppKit calls happen on the main thread (the marker says so).
    unsafe {
        let data = NSData::with_bytes(bytes);
        let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
            log::warn!("could not read the app icon");
            return;
        };
        NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
    }
}

#[cfg(not(target_os = "macos"))]
fn set_app_icon() {}

/// `DWMWA_USE_IMMERSIVE_DARK_MODE`: Windows draws the title bar dark or light to match the app.
#[cfg(target_os = "windows")]
fn set_dark_titlebar(hwnd: isize, dark: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};

    let value: i32 = if dark { 1 } else { 0 };
    let result = unsafe {
        DwmSetWindowAttribute(
            HWND(hwnd as *mut core::ffi::c_void),
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &value as *const i32 as *const core::ffi::c_void,
            core::mem::size_of::<i32>() as u32,
        )
    };
    if let Err(err) = result {
        log::debug!("title bar colour: {err}");
    }
}

#[cfg(not(target_os = "windows"))]
fn set_dark_titlebar(_hwnd: isize, _dark: bool) {}

/// Offset and length of the biggest image inside an ICO file.
#[cfg(target_os = "windows")]
fn largest_icon(bytes: &[u8]) -> Option<(usize, usize)> {
    if bytes.len() < 6 || bytes[2] != 1 {
        return None;
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    let mut best: Option<(u32, usize, usize)> = None;
    for index in 0..count {
        let entry = 6 + index * 16;
        if entry + 16 > bytes.len() {
            return None;
        }
        let width = if bytes[entry] == 0 {
            256
        } else {
            bytes[entry] as u32
        };
        let height = if bytes[entry + 1] == 0 {
            256
        } else {
            bytes[entry + 1] as u32
        };
        let size = u32::from_le_bytes([
            bytes[entry + 8],
            bytes[entry + 9],
            bytes[entry + 10],
            bytes[entry + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            bytes[entry + 12],
            bytes[entry + 13],
            bytes[entry + 14],
            bytes[entry + 15],
        ]) as usize;
        if size == 0 || offset + size > bytes.len() {
            continue;
        }
        let area = width * height;
        if best.is_none_or(|(best_area, _, _)| area > best_area) {
            best = Some((area, offset, size));
        }
    }
    best.map(|(_, offset, size)| (offset, size))
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn finds_the_largest_icon_entry() {
        if let Some((offset, size)) = largest_icon(include_bytes!("../assets/brand/atic-play.ico"))
        {
            assert!(size > 0);
            assert!(offset + size <= include_bytes!("../assets/brand/atic-play.ico").len());
        }
    }
}
