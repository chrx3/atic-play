//! The small dialogs of the app: the menu of a song, "agregar a lista" and the keyboard
//! shortcut reference.
//!
//! All of them are rendered from one place — the [`Dialogs`] state of the model — so a dialog is
//! never left open behind a page change and only one is up at a time.

use gpui::{
    AnyElement, AnyView, App, AppContext as _, ClickEvent, Context, Entity, InteractiveElement,
    IntoElement, ParentElement, Point, SharedString, StatefulInteractiveElement, Styled, Window,
    WindowAppearance, div, prelude::FluentBuilder as _, px,
};
use gpui_m3::{
    Button, Chip, ChoiceRow, Dialog, Icon, Kbd, ListItem, Menu, MenuItem, MotionSettings, Segment,
    SegmentedButtons, SettingRow, SideSheet, SliderSize, Slider, Switch, TextArea, TextField,
    TextFieldEvent, Theme, context_menu, motion::presence,
    theme::{
        text::LABEL as TEXT_LABEL,
        type_scale::{BODY_SMALL, LABEL_MEDIUM, TypeScaleExt},
    },
};

use crate::icons::icon;
use crate::library::{LibTab, Support};
use crate::listen::AccountState;
use crate::lyrics_view;
use crate::model::{Load, Model};
use crate::output;
use crate::providers;
use crate::settings;
use crate::sources;
use crate::sources_ui::imported_summary_of;
use play_provider::{Track, ids};

/// Which dialog was open last, cloned so it can leave with an exit animation after closing.
/// Only the dialog's inputs travel here; the fields keep living in [`Dialogs`].
#[derive(Clone)]
enum LastDialog {
    Song(Track),
    Add(Track),
    NotFound(Track),
    Shortcuts,
    About,
    Preferences,
    Eq,
}

/// What is open, if anything.
pub struct Dialogs {
    /// The menu of one song.
    pub song: Option<Track>,
    /// Where the song menu opens: the click that asked for it (a keyboard click carries the
    /// button's bounds, so the menu still lands next to it).
    pub song_at: Option<Point<gpui::Pixels>>,
    /// "Agregar a lista" for one song.
    pub add: Option<Track>,
    /// An imported song with no match in the active sources, with "Buscarla".
    pub not_found: Option<Track>,
    /// The keyboard shortcut reference.
    pub shortcuts: bool,
    /// "Acerca de Atic Play".
    pub about: bool,
    /// Preferencias (tema, movimiento, registros).
    pub preferences: bool,
    /// The "Ecualizador" dialog (from Preferencias or the "Reproduciendo" sheet).
    pub eq_open: bool,
    /// The dialog that was open last, while its exit animation runs. Updated when a dialog
    /// opens; the flags above still decide when dialogs close and in which order Escape
    /// puts them away.
    last: Option<LastDialog>,
    /// The name of the playlist being created.
    pub text: Entity<TextField>,
    /// The cookies pasted by hand in the account sheet.
    pub cookies: Entity<TextArea>,
    /// The ListenBrainz token and user name, typed in Preferencias. The token travels to the
    /// keyring from a background thread and is cleared from the field right away.
    pub lb_token: Entity<TextField>,
    pub lb_user: Entity<TextField>,
    /// The Last.fm credentials, typed in Preferencias. The API key, the secret and the password
    /// travel to the keyring (or to the session call) from a background thread; the password is
    /// never kept anywhere.
    pub lfm_key: Entity<TextField>,
    pub lfm_secret: Entity<TextField>,
    pub lfm_user: Entity<TextField>,
    pub lfm_pass: Entity<TextField>,
}

impl Dialogs {
    pub fn new(cx: &mut Context<Model>) -> Self {
        let text = cx.new(|cx| {
            TextField::new(cx)
                .placeholder("Nombre de la lista")
                .label("Nueva lista")
        });
        // "Crear y agregar" only works with a name: refresh the dialog while it is typed.
        cx.subscribe(&text, |_model, _field, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed(_)) {
                cx.notify();
            }
        })
        .detach();
        let cookies = cx.new(|cx| {
            TextArea::new(cx)
                .placeholder("Cookie: SID=…; HSID=…")
                .min_rows(3)
                .max_height(px(140.))
        });
        Self {
            song: None,
            song_at: None,
            add: None,
            not_found: None,
            shortcuts: false,
            about: false,
            preferences: false,
            eq_open: false,
            last: None,
            text,
            cookies,
            lb_token: cx.new(|cx| TextField::new(cx).label("Token").placeholder("Tu token").secret(true)),
            lb_user: cx.new(|cx| TextField::new(cx).label("Usuario").placeholder("Tu usuario")),
            lfm_key: cx.new(|cx| TextField::new(cx).label("API key").placeholder("Tu API key").secret(true)),
            lfm_secret: cx.new(|cx| TextField::new(cx).label("API secret").placeholder("Tu API secret").secret(true)),
            lfm_user: cx.new(|cx| TextField::new(cx).label("Usuario").placeholder("Tu usuario")),
            lfm_pass: cx.new(|cx| TextField::new(cx).label("Contraseña").placeholder("Tu contraseña").secret(true)),
        }
    }

    pub fn close(&mut self, cx: &mut Context<Model>) {
        self.song = None;
        self.song_at = None;
        self.add = None;
        self.not_found = None;
        self.shortcuts = false;
        self.about = false;
        self.preferences = false;
        self.eq_open = false;
        cx.notify();
    }
}

impl Model {
    /// Opens the menu of `track` (the "⋮" of a row) at the click that asked for it.
    pub fn open_song_menu(&mut self, track: Track, at: Point<gpui::Pixels>, cx: &mut Context<Model>) {
        self.dialogs.add = None;
        self.dialogs.shortcuts = false;
        self.dialogs.song = Some(track);
        self.dialogs.song_at = Some(at);
        cx.notify();
    }

    /// Opens "agregar a lista" for `track`, and makes sure the playlists are on their way.
    pub fn open_add_to_playlist(&mut self, track: Track, cx: &mut Context<Model>) {
        self.dialogs.song = None;
        self.dialogs.song_at = None;
        self.dialogs.shortcuts = false;
        let support = self.write_support(&track.id);
        // The song goes to the playlists of the source it belongs to, wherever it was found.
        let owner = ids::provider_of(&track.id).map(str::to_string);
        let playlists = self.playlists_of(&track.id);
        self.dialogs.add = Some(track);
        match support {
            Support::Yes => {
                if let Some(owner) = owner
                    && playlists.ready().is_none()
                {
                    self.library_retry_in(&owner, LibTab::Playlists, cx);
                }
            }
            Support::NeedsLogin => self.say("Inicia sesión para guardar canciones en tus listas", cx),
            Support::No => self.say("Esta fuente no guarda listas", cx),
        }
        cx.notify();
    }
}

impl Model {
    // ------------------------------------------------------------ listening accounts

    /// Saves what changed about the listening accounts and restarts the scrobbler thread.
    pub fn set_listen(&mut self, change: impl FnOnce(&mut crate::listen::ListenPrefs), cx: &mut Context<Self>) {
        let mut prefs = settings::listen();
        change(&mut prefs);
        settings::save_listen(&prefs);
        self.rebuild_scrobbler(cx);
        self.refresh_scrobble_queue();
        cx.notify();
    }

    /// Tries the ListenBrainz token on a background thread: on success the token goes to the
    /// keyring, the user name to the prefs, and the scrobbler restarts.
    pub fn probe_listenbrainz(&mut self, cx: &mut Context<Self>) {
        let token = match crate::listen::validate_token(self.dialogs.lb_token.read(cx).text()) {
            Ok(token) => token,
            Err(message) => {
                self.say(message, cx);
                return;
            }
        };
        let user_agent = format!("atic-play/{}", env!("CARGO_PKG_VERSION"));
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let config = play_scrobble::ListenBrainzConfig::new(token.clone(), user_agent);
                    match play_scrobble::ListenBrainzClient::new(&config).validate_token() {
                        Ok(user) => match play_account::save_provider_secret("listenbrainz", &token) {
                            Ok(()) => Ok(user),
                            Err(err) => {
                                log::warn!("listenbrainz: the token could not be saved ({err:#})");
                                Err("No se pudo guardar el token en el llavero".to_string())
                            }
                        },
                        Err(error) => Err(error.to_string()),
                    }
                })
                .await;
            this.update(cx, |model, cx| {
                match outcome {
                    Ok(user) => {
                        model.dialogs.lb_token.update(cx, |field, cx| {
                            field.set_text("", cx);
                            cx.notify();
                        });
                        model.dialogs.lb_user.update(cx, |field, cx| {
                            field.set_text(user.clone(), cx);
                            cx.notify();
                        });
                        model.set_listen(
                            |prefs| {
                                prefs.listenbrainz_enabled = true;
                                prefs.listenbrainz_username = user.clone();
                            },
                            cx,
                        );
                        model.say(format!("Conectado como {user}"), cx);
                    }
                    Err(message) => model.say(message, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Trades the Last.fm user and password for a session key, on a background thread. The
    /// password only travels inside that call: the keyring keeps the API credentials and the
    /// session key, never the password.
    pub fn connect_lastfm(&mut self, cx: &mut Context<Self>) {
        let login = crate::listen::LastFmLogin {
            api_key: self.dialogs.lfm_key.read(cx).text().trim().to_string(),
            api_secret: self.dialogs.lfm_secret.read(cx).text().trim().to_string(),
            username: self.dialogs.lfm_user.read(cx).text().trim().to_string(),
            password: self.dialogs.lfm_pass.read(cx).text().to_string(),
        };
        if let Err(message) = crate::listen::validate_lastfm(&login) {
            self.say(message, cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let client = play_scrobble::LastFmClient::new(&play_scrobble::LastFmConfig {
                        api_key: login.api_key.clone(),
                        api_secret: login.api_secret.clone(),
                        session_key: None,
                        username: (!login.username.trim().is_empty()).then(|| login.username.clone()),
                        enabled: true,
                    });
                    match client.get_mobile_session(&login.username, &login.password) {
                        Ok(session) => {
                            let secret = crate::listen::LastFmSecret {
                                api_key: login.api_key.clone(),
                                api_secret: login.api_secret.clone(),
                                session_key: session.key.clone(),
                            };
                            match play_account::save_provider_secret("lastfm", &secret.encode()) {
                                Ok(()) => Ok(session.username.clone()),
                                Err(err) => {
                                    log::warn!("lastfm: the session could not be saved ({err:#})");
                                    Err("No se pudo guardar la sesión en el llavero".to_string())
                                }
                            }
                        }
                        Err(error) => Err(error.to_string()),
                    }
                })
                .await;
            this.update(cx, |model, cx| {
                match outcome {
                    Ok(user) => {
                        for field in [&model.dialogs.lfm_key, &model.dialogs.lfm_secret, &model.dialogs.lfm_pass] {
                            field.update(cx, |field, cx| {
                                field.set_text("", cx);
                                cx.notify();
                            });
                        }
                        model.dialogs.lfm_user.update(cx, |field, cx| {
                            field.set_text(user.clone(), cx);
                            cx.notify();
                        });
                        model.set_listen(
                            |prefs| {
                                prefs.lastfm_enabled = true;
                                prefs.lastfm_username = user.clone();
                            },
                            cx,
                        );
                        model.say(format!("Conectado como {user}"), cx);
                    }
                    Err(message) => model.say(message, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Imports the loved songs of a service into "Importadas" as its own list, on a background
    /// thread: `service` is `lastfm` or `listenbrainz`.
    pub fn import_loved(&mut self, service: &'static str, cx: &mut Context<Self>) {
        let prefs = settings::listen();
        let (enabled, username) = match service {
            "lastfm" => (prefs.lastfm_enabled, prefs.lastfm_username.clone()),
            _ => (prefs.listenbrainz_enabled, prefs.listenbrainz_username.clone()),
        };
        if !enabled || username.trim().is_empty() {
            self.say("Conecta la cuenta primero", cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move { loved_songs_of(service, &username) })
                .await;
            this.update(cx, |model, cx| match outcome {
                Ok(songs) => model.merge_loved(service, songs, cx),
                Err(message) => model.say(message, cx),
            })
            .ok();
        })
        .detach();
    }

    /// Adds the loved songs as their own list of "Importadas", saving and reloading the provider.
    fn merge_loved(&mut self, service: &'static str, songs: Vec<play_scrobble::ImportedTrack>, cx: &mut Context<Self>) {
        if songs.is_empty() {
            self.say("Esa cuenta no tiene queridas", cx);
            return;
        }
        let dir = settings::scrobble_dir();
        let count = songs.len();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let mut library = play_import::load(&dir).unwrap_or_else(|_| {
                        play_import::ImportedLibrary::empty(play_import::ImportSource::Unknown)
                    });
                    let id = format!("loved-{service}");
                    library.playlists.retain(|playlist| playlist.id != id);
                    library.playlists.push(play_import::ImportedPlaylist {
                        id,
                        name: crate::listen::loved_list_name(if service == "lastfm" { "Last.fm" } else { "ListenBrainz" }),
                        snapshot_id: None,
                        metadata_only: false,
                        tracks: songs
                            .into_iter()
                            .map(|song| play_import::ImportedTrack {
                                title: song.title,
                                artists: vec![song.artist],
                                album: song.album,
                                duration_ms: song.duration_ms,
                                isrc: song.isrc,
                                mbid: song.mbid,
                                source_uri: None,
                            })
                            .collect(),
                    });
                    match play_import::save(&dir, &library) {
                        Ok(()) => Ok(providers::build_imported(&dir)),
                        Err(error) => Err(error.to_string()),
                    }
                })
                .await;
            this.update(cx, |model, cx| match outcome {
                Ok(provider) => {
                    let summary = imported_summary_of(&provider);
                    model.sources.imported = Some(provider);
                    model.sources.imported_summary = summary;
                    model.rebuild_hub(cx);
                    model.refresh_source_status(cx);
                    model.library_sources_changed(cx);
                    model.say(format!("Agregaste {count} queridas a Importadas"), cx);
                    cx.notify();
                }
                Err(message) => model.say(message, cx),
            })
            .ok();
        })
        .detach();
    }
}

/// Imports the loved songs of a service (`lastfm` or `listenbrainz`), on a background thread.
/// The secrets come from the keyring; the user name from the prefs. Errors are Spanish and carry
/// no secret.
fn loved_songs_of(service: &str, username: &str) -> Result<Vec<play_scrobble::ImportedTrack>, String> {
    let secret_of = |id: &str| {
        play_account::load_provider_secret(id)
            .ok()
            .flatten()
            .map(|secret| secret.expose().to_string())
            .unwrap_or_default()
    };
    if service == "lastfm" {
        let Some(secret) = crate::listen::LastFmSecret::decode(&secret_of("lastfm")) else {
            return Err("Falta iniciar sesión con Last.fm".to_string());
        };
        if !secret.is_complete() {
            return Err("Falta iniciar sesión con Last.fm".to_string());
        }
        let client = play_scrobble::LastFmClient::new(&play_scrobble::LastFmConfig {
            api_key: secret.api_key,
            api_secret: secret.api_secret,
            session_key: Some(secret.session_key),
            username: Some(username.to_string()),
            enabled: true,
        });
        client.import_loved_tracks(username).map_err(|error| error.to_string())
    } else {
        let token = secret_of("listenbrainz");
        if token.trim().is_empty() {
            return Err("Falta iniciar sesión con ListenBrainz".to_string());
        }
        let user_agent = format!("atic-play/{}", env!("CARGO_PKG_VERSION"));
        let config = play_scrobble::ListenBrainzConfig::new(token, user_agent);
        play_scrobble::ListenBrainzClient::new(&config)
            .import_loved_tracks(username)
            .map_err(|error| error.to_string())
    }
}

/// The "⋮" button of a queue row in the playing sheet.
pub fn song_menu_button(
    model: &Entity<Model>,
    track: Track,
    id: impl Into<SharedString>,
) -> AnyElement {
    let entity = model.clone();
    gpui_m3::IconButton::new(id.into(), icon("grip"))
        .size(px(40.))
        .tooltip("Más opciones")
        .on_click(move |event, _, cx| {
            cx.stop_propagation();
            let at = event.position();
            entity.update(cx, |model, cx| model.open_song_menu(track.clone(), at, cx));
        })
        .into_any_element()
}

/// Every dialog that is open, as one element for the shell to place over the window.
///
/// The dialog that just closed keeps rendering while `presence` reports its exit, with the
/// same inputs it had: `Dialog::exit` fades it out instead of dropping it in seco. The song
/// menu is a `Menu` with no exit of its own, so its wrapper fades with the same progress.
pub fn render(
    model: &Entity<Model>,
    view_height: f32,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    if model.read(cx).sources.open {
        return Some(crate::sources_ui::dialog(model, view_height, cx));
    }
    let current = {
        let model = model.read(cx);
        if model.dialogs.eq_open {
            Some(LastDialog::Eq)
        } else if model.dialogs.about {
            Some(LastDialog::About)
        } else if model.dialogs.preferences {
            Some(LastDialog::Preferences)
        } else if model.dialogs.shortcuts {
            Some(LastDialog::Shortcuts)
        } else if let Some(track) = model.dialogs.add.clone() {
            Some(LastDialog::Add(track))
        } else if let Some(track) = model.dialogs.song.clone() {
            Some(LastDialog::Song(track))
        } else {
            model.dialogs.not_found.clone().map(LastDialog::NotFound)
        }
    };
    if let Some(ref current) = current {
        // No `notify`: the dialog is already up, this only remembers it for its exit.
        model.update(cx, |model, _| {
            model.dialogs.last = Some(current.clone());
        });
    }
    let show = current.is_some();
    let last = current.or_else(|| model.read(cx).dialogs.last.clone());
    // While open the progress is 1; once closed it falls to 0 and this returns `None`.
    let progress = presence("dialogs", show, window, cx)?;
    let last = last?;
    Some(match last {
        LastDialog::Eq => eq_dialog(model, progress, cx),
        LastDialog::About => about_dialog(model, progress, cx),
        LastDialog::Preferences => preferences_dialog(model, progress, cx),
        LastDialog::Shortcuts => shortcuts_dialog(model, progress, cx),
        LastDialog::Add(track) => add_dialog(model, track, progress, cx),
        LastDialog::Song(track) => song_dialog(model, track, progress, cx),
        LastDialog::NotFound(track) => not_found_dialog(model, track, progress, cx),
    })
}

fn dismiss(model: &Entity<Model>) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let model = model.clone();
    move |_, _, cx| {
        model.update(cx, |model, cx| model.dialogs.close(cx));
    }
}

/// "Me gusta / Agregar a lista / a la cola" for one song, as a menu anchored at the "⋮" that
/// asked for it. A click outside puts it away; Escape reaches the shell, which closes it.
fn song_dialog(model: &Entity<Model>, track: Track, exit: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (liked, support, anchor) = {
        let model = model.read(cx);
        (
            model.is_liked(&track.id),
            model.write_support(&track.id),
            model.dialogs.song_at,
        )
    };
    // What the source of the song cannot do is not offered.
    let signed_in = support == Support::Yes;
    let writable = support != Support::No;
    let subtitle = track.subtitle();

    let like = {
        let entity = model.clone();
        let track2 = track.clone();
        MenuItem::new("song-like", if liked { "Quitar de Me gusta" } else { "Me gusta" })
            .leading(
                Icon::new(icon(if liked { "heart-filled" } else { "heart" }))
                    .size(px(17.))
                    .color(if liked { s.primary } else { s.on_surface_variant }),
            )
            .sublabel(if signed_in {
                "Se guarda en tu cuenta"
            } else {
                "Inicia sesión para guardarlo"
            })
            .on_click(move |_, _, cx| {
                entity.update(cx, |model, cx| {
                    model.toggle_like(track2.clone(), cx);
                    model.dialogs.close(cx);
                });
            })
    };
    let add = {
        let entity = model.clone();
        let track2 = track.clone();
        MenuItem::new("song-add", "Agregar a lista")
            .icon(icon("queue"))
            .sublabel(if signed_in {
                "Elige una lista tuya, o crea una"
            } else {
                "Inicia sesión para usar tus listas"
            })
            .on_click(move |_, _, cx| {
                entity.update(cx, |model, cx| {
                    model.open_add_to_playlist(track2.clone(), cx);
                });
            })
    };
    let play = {
        let entity = model.clone();
        let track2 = track.clone();
        MenuItem::new("song-play", "Reproducir ahora")
            .icon(icon("play"))
            .on_click(move |_, _, cx| {
                let track2 = track2.clone();
                entity.update(cx, |model, cx| {
                    model.dialogs.close(cx);
                    model.play_now(track2, cx);
                });
            })
    };
    let play_next = {
        let entity = model.clone();
        let track2 = track.clone();
        MenuItem::new("song-next", "Reproducir a continuación")
            .icon(icon("next"))
            .on_click(move |_, _, cx| {
                let track2 = track2.clone();
                entity.update(cx, |model, cx| {
                    model.dialogs.close(cx);
                    model.play_next(track2, cx);
                });
            })
    };
    let to_queue = {
        let entity = model.clone();
        let track2 = track.clone();
        MenuItem::new("song-queue", "Agregar a la cola")
            .icon("plus")
            .on_click(move |_, _, cx| {
                let track2 = track2.clone();
                entity.update(cx, |model, cx| {
                    model.dialogs.close(cx);
                    model.add_to_queue(track2, cx);
                });
            })
    };

    let header = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(Icon::new(icon("music")).size(px(16.)).color(s.primary))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(13.))
                        .font_weight(gpui::FontWeight(600.))
                        .text_color(s.on_surface)
                        .child(track.title.clone()),
                ),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(s.on_surface_variant)
                .child(subtitle),
        );
    let mut menu = Menu::new("song-menu")
        .width(320.)
        .header(header)
        .item(like);
    if writable {
        menu = menu.item(add).separator();
    }
    menu = menu.item(play).item(play_next).item(to_queue);

    // The click that opened the menu is where it floats; without one it falls back to the
    // middle of a review-size window.
    let anchor = anchor.unwrap_or_else(|| gpui::point(px(550.), px(380.)));
    let dismiss_out = {
        let model = model.clone();
        move |_: &gpui::MouseDownEvent, _: &mut Window, cx: &mut App| {
            model.update(cx, |model, cx| model.dialogs.close(cx));
        }
    };
    context_menu(
        anchor,
        div()
            .id("song-menu")
            .opacity(exit)
            .on_mouse_down_out(dismiss_out)
            .child(menu),
    )
    .into_any_element()
}

/// An imported song with no match in the active sources: it cannot sound, but the user can look
/// for it elsewhere.
fn not_found_dialog(model: &Entity<Model>, track: Track, exit: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    Dialog::new("not-found")
        .exit(exit)
        .on_dismiss(dismiss(model))
        .icon("search")
        .title(format!("No encontré «{}»", track.title))
        .width(px(430.))
        .child(
            div()
                .text_size(px(13.))
                .text_color(s.on_surface_variant)
                .child("No está en tus fuentes activas, así que no puede sonar desde aquí."),
        )
        .action(Button::new("not-found-close", "Cerrar").on_click(dismiss(model)))
        .action({
            let entity = model.clone();
            let track = track.clone();
            Button::new("not-found-search", "Buscarla").filled().on_click(move |_, _, cx| {
                entity.update(cx, |model, cx| model.search_not_found(track.clone(), cx));
            })
        })
        .into_any_element()
}

/// The playlists of the source the song belongs to, plus a new one.
fn add_dialog(model: &Entity<Model>, track: Track, exit: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (state, field) = {
        let model = model.read(cx);
        (model.playlists_of(&track.id), model.dialogs.text.clone())
    };

    let mut rows = div().flex().flex_col().gap(px(2.));
    match state {
        Load::Idle | Load::Loading => {
            rows = rows.child(
                div()
                    .py(px(18.))
                    .text_size(px(13.))
                    .text_color(s.on_surface_variant)
                    .child("Cargando tus listas…"),
            );
        }
        Load::Failed(error) => {
            rows = rows.child(
                div()
                    .py(px(18.))
                    .text_size(px(13.))
                    .text_color(s.error)
                    .child(crate::page::human_error(&error)),
            );
        }
        Load::Ready(lists) if lists.is_empty() => {
            rows = rows.child(
                div()
                    .py(px(18.))
                    .text_size(px(13.))
                    .text_color(s.on_surface_variant)
                    .child("Todavía no tienes listas: crea una abajo."),
            );
        }
        Load::Ready(lists) => {
            for (index, playlist) in lists.iter().enumerate() {
                let entity = model.clone();
                let (playlist_id, title) = (playlist.id.clone(), playlist.title.clone());
                let track = track.clone();
                rows = rows.child(
                    ListItem::new(("add-to", index), title)
                        .subtitle(playlist.author.clone().unwrap_or_default())
                        .leading(
                            Icon::new(icon("queue"))
                                .size(px(18.))
                                .color(s.on_surface_variant),
                        )
                        .on_click(move |_, _, cx| {
                            let track = track.clone();
                            entity.update(cx, |model, cx| {
                                model.add_to_playlist(playlist_id.clone(), track, cx)
                            });
                        }),
                );
            }
        }
    }

    let create = {
        let entity = model.clone();
        let field = field.clone();
        let track2 = track.clone();
        let name_empty = field.read(cx).text().trim().is_empty();
        Button::new("add-create", "Crear y agregar")
            .filled()
            .disabled(name_empty)
            .on_click(move |_, _, cx| {
                let title = field.read(cx).text().to_string();
                let track2 = track2.clone();
                entity.update(cx, |model, cx| {
                    model.create_playlist_with(title.clone(), track2.clone(), cx)
                });
            })
    };

    Dialog::new("add-to-playlist")
        .exit(exit)
        .on_dismiss(dismiss(model))
        .icon(icon("queue"))
        .title("Agregar a una lista")
        .width(px(460.))
        .child(
            div()
                .text_size(px(13.))
                .text_color(s.on_surface_variant)
                .child(format!("«{}» — {}", track.title, track.artist)),
        )
        // Every list of that source, scrolling when they do not fit.
        .child(
            div()
                .id("add-to-playlist-scroll")
                .max_h(px(260.))
                .overflow_y_scroll()
                .child(rows),
        )
        .child(div().pt(px(6.)).child(AnyView::from(field)))
        .action(Button::new("add-close", "Cancelar").on_click(dismiss(model)))
        .action(create)
        .into_any_element()
}

/// The shortcut reference: the same list the bindings are built from.
fn shortcuts_dialog(model: &Entity<Model>, exit: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let mut rows = div().flex().flex_col().gap(px(2.));
    for (index, (keys, what)) in crate::shortcuts::BINDINGS.iter().enumerate() {
        rows = rows.child(
            ListItem::new(("shortcut", index), *what)
                .trailing(
                    div().flex().gap(px(6.)).children(
                        keys.split('+')
                            .map(|key| Kbd::new(key.trim().to_string()).small(true)),
                    ),
                ),
        );
    }
    Dialog::new("shortcuts")
        .exit(exit)
        .on_dismiss(dismiss(model))
        .icon(icon("music"))
        .title("Atajos de teclado")
        .width(px(470.))
        .child(
            div()
                .text_size(TEXT_LABEL)
                .text_color(s.on_surface_variant)
                .child(crate::shortcuts::summary()),
        )
        .child(
            div()
                .id("shortcuts-scroll")
                .max_h(px(430.))
                .overflow_y_scroll()
                .child(rows),
        )
        .action(Button::new("shortcuts-close", "Listo").filled().on_click(dismiss(model)))
        .into_any_element()
}

/// "Acerca de Atic Play": name, version, licence and what it is built with.
fn about_dialog(model: &Entity<Model>, exit: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let version = env!("CARGO_PKG_VERSION");
    let row = |id: &'static str, label: &'static str, value: String| {
        SettingRow::new(id, label).control(
            div()
                .text_size(TEXT_LABEL)
                .text_color(s.on_surface)
                .child(value),
        )
    };
    Dialog::new("about")
        .exit(exit)
        .on_dismiss(dismiss(model))
        .icon(icon("music"))
        .title("Atic Play")
        .width(px(420.))
        .child(
            div()
                .text_size(px(13.))
                .text_color(s.on_surface)
                .child("Un reproductor de YouTube Music, rápido y liviano."),
        )
        .child(
            div()
                .mt(px(8.))
                .flex()
                .flex_col()
                .child(row("about-version", "Versión", version.to_string()))
                .child(row("about-built", "Hecho con", "Rust, GPUI y gpui-m3".into()))
                .child(row("about-lyrics", "Letras", "LRCLIB".into()))
                .child(row("about-licence", "Licencia", "MIT OR Apache-2.0".into())),
        )
        .child(
            div()
                .mt(px(10.))
                .text_size(px(11.5))
                .text_color(s.on_surface_variant)
                .child("Proyecto personal, no afiliado a Google ni a YouTube."),
        )
        .action(Button::new("about-close", "Cerrar").filled().on_click(dismiss(model)))
        .into_any_element()
}

/// Preferencias: the theme (and going back to the system), less movement, and the logs.
fn preferences_dialog(model: &Entity<Model>, exit: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let saved = settings::dark();
    let selected = match saved {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    let reduced = MotionSettings::get(cx).reduced;

    let theme = SegmentedButtons::new(
        "preferences-theme",
        [
            Segment::label("Sistema"),
            Segment::label("Claro"),
            Segment::label("Oscuro"),
        ],
        selected,
    )
    .on_change({
        let model = model.clone();
        move |index, window, cx| {
            let choice = match index {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            };
            settings::save_theme_option(choice);
            let dark = match choice {
                Some(dark) => dark,
                None => matches!(
                    window.appearance(),
                    WindowAppearance::Dark | WindowAppearance::VibrantDark
                ),
            };
            model.update(cx, |model, cx| model.set_dark(dark, cx));
            let scheme = model.read(cx).scheme();
            Theme::set_scheme(scheme, dark, cx);
            cx.refresh_windows();
        }
    });

    let motion = {
        let model = model.clone();
        Switch::new("preferences-motion", reduced).on_toggle(move |on, _, cx| {
            settings::save_reduce_motion(Some(on));
            cx.set_global(MotionSettings {
                time_scale: 1.,
                reduced: on,
            });
            // The dialog is built from the saved setting: notify so the switch paints its state.
            model.update(cx, |_, cx| cx.notify());
            cx.refresh_windows();
        })
    };

    SideSheet::modal("preferences")
        .exit(exit)
        .title("Preferencias")
        .width(px(400.))
        .on_close(dismiss(model))
        .on_dismiss(dismiss(model))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(16.))
                .pb(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .type_style(LABEL_MEDIUM)
                                .text_color(s.on_surface)
                                .child("Tema"),
                        )
                        .child(theme),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .text_color(s.on_surface)
                                        .child("Reducir movimiento"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(s.on_surface_variant)
                                        .child("Menos animaciones, también en las portadas."),
                                ),
                        )
                        .child(motion),
                )
                .child(sources_row(model))
                .child(listen_block(model, cx))
                .child(lyrics_block(model, cx))
                .child(audio_block(model, cx))
                .child(playback_block(model, cx))
                .children(menu_bar_block(model, cx))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .text_color(s.on_surface)
                                        .child("Registros"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(s.on_surface_variant)
                                        .child("Lo que pasó en las últimas ejecuciones."),
                                ),
                        )
                        .child(Button::new("preferences-logs", "Abrir carpeta").on_click(
                            |_, _, _| {
                                open_logs_folder()
                            },
                        )),
                ),
        )
        .action(Button::new("preferences-close", "Listo").filled().on_click(dismiss(model)))
        .into_any_element()
}

/// A title with what it does under it, and its control at the end, as a [`SettingRow`].
fn pref_row(
    id: impl Into<gpui::ElementId>,
    title: impl Into<gpui::SharedString>,
    help: impl Into<gpui::SharedString>,
    control: impl IntoElement,
) -> AnyElement {
    SettingRow::new(id, title)
        .description(help)
        .control(control)
        .into_any_element()
}

/// The way into the sheet of sources.
fn sources_row(model: &Entity<Model>) -> AnyElement {
    let model = model.clone();
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(
            Button::new("preferences-sources", "Fuentes de música")
                .tonal()
                .icon("plug")
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.open_sources(cx))),
        )
        .into_any_element()
}

/// "Cuentas de escucha": scrobbling to ListenBrainz and Last.fm, and the server reports.
/// Secrets travel to the keyring from background threads; the prefs only keep names and switches.
fn listen_block(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (prefs, statuses, queue, lb_token, lb_user, lfm_key, lfm_secret, lfm_user, lfm_pass) = {
        let state = model.read(cx);
        (
            settings::listen(),
            state.scrobble_statuses(),
            state.scrobble_queue,
            state.dialogs.lb_token.clone(),
            state.dialogs.lb_user.clone(),
            state.dialogs.lfm_key.clone(),
            state.dialogs.lfm_secret.clone(),
            state.dialogs.lfm_user.clone(),
            state.dialogs.lfm_pass.clone(),
        )
    };
    let lb_state = AccountState::of(statuses.listenbrainz, prefs.listenbrainz_enabled, queue.0);
    let lfm_state = AccountState::of(statuses.lastfm, prefs.lastfm_enabled, queue.1);

    let toggle = |id: &'static str, on: bool, change: fn(&mut crate::listen::ListenPrefs, bool)| {
        let model = model.clone();
        Switch::new(id, on).on_toggle(move |on, _, cx| {
            model.update(cx, |model, cx| model.set_listen(|prefs| change(prefs, on), cx));
        })
    };
    let lb_toggle = toggle("listen-lb", prefs.listenbrainz_enabled, |prefs, on| prefs.listenbrainz_enabled = on);
    let lfm_toggle = toggle("listen-lfm", prefs.lastfm_enabled, |prefs, on| prefs.lastfm_enabled = on);
    let server_toggle = toggle("listen-server", prefs.report_server, |prefs, on| prefs.report_server = on);
    let ytmusic_toggle = toggle("listen-ytmusic", prefs.report_ytmusic, |prefs, on| prefs.report_ytmusic = on);

    let lb_probe = {
        let model = model.clone();
        Button::new("listen-lb-probe", "Probar")
            .tonal()
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.probe_listenbrainz(cx)))
    };
    let lb_loved = {
        let model = model.clone();
        Button::new("listen-lb-loved", "Importar mis Me gusta")
            .text()
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.import_loved("listenbrainz", cx)))
    };
    let lfm_connect = {
        let model = model.clone();
        Button::new("listen-lfm-connect", "Conectar")
            .tonal()
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.connect_lastfm(cx)))
    };
    let lfm_loved = {
        let model = model.clone();
        Button::new("listen-lfm-loved", "Importar mis Me gusta")
            .text()
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.import_loved("lastfm", cx)))
    };

    let account_row = |id: &'static str, title: &'static str, help: String, control: AnyElement| -> AnyElement {
        SettingRow::new(id, title)
            .description(help)
            .control(control)
            .into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child("Cuentas de escucha"))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(account_row(
                    "listen-lb-row",
                    "ListenBrainz",
                    format!("Estado: {}", lb_state.text(queue.0)),
                    lb_toggle.into_any_element(),
                ))
                .child(AnyView::from(lb_token))
                .child(AnyView::from(lb_user))
                .child(
                    div()
                        .type_style(BODY_SMALL)
                        .text_color(s.on_surface_variant)
                        .child("El token está en tu perfil de ListenBrainz (tus datos de escucha)."),
                )
                .child(div().flex().items_center().gap(px(8.)).child(lb_probe).child(lb_loved)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(account_row(
                    "listen-lfm-row",
                    "Last.fm",
                    format!("Estado: {}", lfm_state.text(queue.1)),
                    lfm_toggle.into_any_element(),
                ))
                .child(AnyView::from(lfm_key))
                .child(AnyView::from(lfm_secret))
                .child(AnyView::from(lfm_user))
                .child(AnyView::from(lfm_pass))
                .child(
                    div()
                        .type_style(BODY_SMALL)
                        .text_color(s.on_surface_variant)
                        .child("Crea una app de uso personal en last.fm/api y pega su API key y su API secret; la contraseña solo pide la sesión y no se guarda."),
                )
                .child(div().flex().items_center().gap(px(8.)).child(lfm_connect).child(lfm_loved)),
        )
        .child(account_row(
            "listen-server-row",
            "Informar reproducciones a mi servidor",
            "Tu Subsonic o Jellyfin muestra lo que suena.".to_string(),
            server_toggle.into_any_element(),
        ))
        .child(account_row(
            "listen-ytmusic-row",
            "Registrar en YouTube Music",
            "Lo que escuchas aquí entra al historial de tu cuenta de YouTube Music y mejora sus recomendaciones.".to_string(),
            ytmusic_toggle.into_any_element(),
        ))
        .into_any_element()
}

/// "Letra": how far ahead of the clock the lyrics run. Bluetooth headphones add their own delay,
/// so the lines may need to come a bit sooner than the speakers of the laptop ask for.
fn lyrics_block(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let offset = model.read(cx).lyrics_offset_ms;
    let slider = Slider::new(
        "lyrics-offset",
        offset as f32,
        lyrics_view::OFFSET_MIN_MS as f32..=lyrics_view::OFFSET_MAX_MS as f32,
    )
    .step(lyrics_view::OFFSET_STEP_MS as f32)
    .size(SliderSize::S)
    .width(px(260.))
    .on_change({
        let model = model.clone();
        move |value, _, cx| {
            let offset_ms = lyrics_view::sanitize_offset_ms(f64::from(value));
            model.update(cx, |model, cx| {
                model.set_lyrics_offset_ms(offset_ms, cx);
            });
        }
    });
    let reset = Button::new("lyrics-offset-reset", "Restablecer")
        .tonal()
        .disabled(offset == lyrics_view::DEFAULT_OFFSET_MS)
        .on_click({
            let model = model.clone();
            move |_, _, cx| {
                model.update(cx, |model, cx| {
                    model.set_lyrics_offset_ms(lyrics_view::DEFAULT_OFFSET_MS, cx);
                });
            }
        });
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child("Letra"))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_size(px(13.)).text_color(s.on_surface).child("Ajuste de la letra"))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(s.on_surface_variant)
                        .child(lyrics_view::offset_text(offset)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(slider)
                .child(reset),
        )
        .child(
            div()
                .text_size(px(11.5))
                .text_color(s.on_surface_variant)
                .child("Con auriculares Bluetooth suele servir un valor más alto: la letra llega antes que el sonido."),
        )
        .into_any_element()
}

/// "Barra de menú" (macOS): the item with the quick controls, and what closing the window does.
#[cfg(target_os = "macos")]
fn menu_bar_block(model: &Entity<Model>, cx: &mut App) -> Option<AnyElement> {
    let s = *Theme::of(cx);
    let prefs = settings::menu_bar();
    // The dialog is built from the saved setting: notify so the switch paints its state.
    let toggle = |id: &'static str, on: bool, change: fn(&mut settings::MenuBarPrefs, bool)| {
        let model = model.clone();
        Switch::new(id, on).on_toggle(move |on, _, cx| {
            let mut prefs = settings::menu_bar();
            change(&mut prefs, on);
            settings::save_menu_bar(prefs);
            model.update(cx, |_, cx| cx.notify());
        })
    };
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child("Barra de menú"))
            .child(pref_row(
                "pref-menubar-icon",
                "Mostrar Atic Play en la barra de menú",
                "Pausa, cambia de canción y vuelve a la ventana.",
                toggle("menubar-icon", prefs.show_icon, |prefs, on| prefs.show_icon = on),
            ))
            .child(pref_row(
                "pref-menubar-keep",
                "Al cerrar la ventana, seguir sonando",
                "Sin esto, cerrar la ventana sale de la app.",
                toggle("menubar-keep", prefs.keep_playing_on_close, |prefs, on| {
                    prefs.keep_playing_on_close = on
                }),
            ))
            .into_any_element(),
    )
}

#[cfg(not(target_os = "macos"))]
fn menu_bar_block(_model: &Entity<Model>, _cx: &mut App) -> Option<AnyElement> {
    None
}

/// "Audio": the quality, the data saver, the volume and what to do when a source fails. Every
/// change is saved and reaches the next song at once.
fn audio_block(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (audio, normalization, engine_ready, rows, listing, native_rate) = {
        let model = model.read(cx);
        (
            model.prefs.audio.clone(),
            model.normalization_choice(),
            model.audio.available(),
            output::device_rows(&model.output.devices, model.output.chosen.as_deref()),
            model.output.listing && !model.output.listed,
            model.output.native_rate,
        )
    };

    let quality = SegmentedButtons::new(
        "audio-quality",
        sources::CAP_CHOICES.map(|quality| Segment::label(sources::quality_name(quality))),
        sources::cap_index(audio.max_quality),
    )
    .dense(true)
    .on_change({
        let model = model.clone();
        move |index, _, cx| {
            let quality = sources::cap_from_index(index);
            model.update(cx, |model, cx| model.update_prefs(|prefs| prefs.audio.max_quality = quality, cx));
        }
    });
    let saver = Switch::new("audio-saver", audio.data_saver).on_toggle({
        let model = model.clone();
        move |on, _, cx| {
            model.update(cx, |model, cx| model.update_prefs(|prefs| prefs.audio.data_saver = on, cx));
        }
    });
    let saver_cap = SegmentedButtons::new(
        "audio-saver-cap",
        sources::SAVER_CHOICES.map(|quality| Segment::label(sources::quality_name(quality))),
        sources::saver_index(audio.data_saver_max_quality),
    )
    .dense(true)
    .on_change({
        let model = model.clone();
        move |index, _, cx| {
            let quality = sources::saver_from_index(index);
            model.update(cx, |model, cx| {
                model.update_prefs(|prefs| prefs.audio.data_saver_max_quality = quality, cx)
            });
        }
    });
    let normalize = SegmentedButtons::new(
        "audio-normalize",
        [Segment::label("Apagada"), Segment::label("Por canción"), Segment::label("Por álbum")],
        normalization,
    )
    .dense(true)
    .on_change({
        let model = model.clone();
        move |index, _, cx| model.update(cx, |model, cx| model.set_normalization(index, cx))
    });
    let fallback = Switch::new("audio-fallback", audio.fallback).on_toggle({
        let model = model.clone();
        move |on, _, cx| {
            model.update(cx, |model, cx| model.update_prefs(|prefs| prefs.audio.fallback = on, cx));
        }
    });

    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child("Audio"))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(13.)).text_color(s.on_surface).child("Calidad máxima"))
                .child(quality),
        )
        .child(pref_row("pref-saver", "Ahorrar datos", "Pide menos calidad para gastar menos datos.", saver))
        .when(audio.data_saver, |block| {
            block.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(div().text_size(px(13.)).text_color(s.on_surface).child("Tope al ahorrar datos"))
                    .child(saver_cap),
            )
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(13.)).text_color(s.on_surface).child("Normalizar volumen"))
                .child(normalize),
        )
        .child(pref_row(
            "pref-fallback",
            "Probar la siguiente fuente si falla",
            "Si una fuente no puede sonar la canción, se intenta con la que sigue.",
            fallback,
        ))
        // Without an engine there is no sound to send anywhere.
        .when(engine_ready, |block| {
            block
                .child(output_picker(model, &s, rows, listing))
                .child(pref_row(
                    "pref-native-rate",
                    "Usar la frecuencia original de la canción",
                    "Evita convertirla si tu dispositivo lo permite. Se nota desde la siguiente canción.",
                    Switch::new("audio-native-rate", native_rate).on_toggle({
                        let model = model.clone();
                        move |on, _, cx| model.update(cx, |model, cx| model.set_native_rate(on, cx))
                    }),
                ))
        })
        .into_any_element()
}

/// "Salida de audio": the system's default and every device, one to choose. The list was asked
/// for away from the window when the preferences opened.
fn output_picker(
    model: &Entity<Model>,
    s: &gpui_m3::Scheme,
    rows: Vec<output::DeviceRow>,
    listing: bool,
) -> AnyElement {
    let mut list = div().flex().flex_col().gap(px(4.));
    for (index, row) in rows.into_iter().enumerate() {
        let model = model.clone();
        let id = row.id.clone();
        let mut choice = ChoiceRow::radio(("audio-output", index), row.label, row.selected)
            .on_click(move |_, _, cx| {
                let id = id.clone();
                model.update(cx, |model, cx| model.choose_output_device(id, cx));
            });
        if let Some(description) = row.description {
            choice = choice.description(description);
        }
        list = list.child(choice);
    }
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(div().text_size(px(13.)).text_color(s.on_surface).child("Salida de audio"))
        .child(list)
        .when(listing, |column| {
            column.child(
                div()
                    .text_size(px(11.5))
                    .text_color(s.on_surface_variant)
                    .child("Buscando dispositivos…"),
            )
        })
        .into_any_element()
}

/// "Reproducción": gapless, crossfade, pitch, silence skipping and the way into the EQ.
fn playback_block(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (gapless, crossfade_secs, preserve_pitch, skip) = {
        let state = model.read(cx);
        (
            state.gapless,
            state.crossfade_secs,
            state.preserve_pitch,
            state.skip_silence,
        )
    };
    let gapless_switch = {
        let model = model.clone();
        Switch::new("play-gapless", gapless).on_toggle(move |on, _, cx| {
            model.update(cx, |model, cx| model.set_gapless(on, cx));
        })
    };
    let crossfade_slider = {
        let model = model.clone();
        Slider::new("play-crossfade", f32::from(crossfade_secs), 0.0..=12.0)
            .step(1.0)
            .size(SliderSize::S)
            .width(px(200.))
            .on_change(move |value, _, cx| {
                model.update(cx, |model, cx| model.set_crossfade(value as u8, cx));
            })
    };
    let pitch_switch = {
        let model = model.clone();
        Switch::new("play-pitch", preserve_pitch).on_toggle(move |on, _, cx| {
            model.update(cx, |model, cx| model.set_preserve_pitch(on, cx));
        })
    };
    let skip_switch = {
        let model = model.clone();
        Switch::new("play-skip", skip.enabled).on_toggle(move |on, _, cx| {
            let mut next = model.read(cx).skip_silence;
            next.enabled = on;
            model.update(cx, |model, cx| model.set_skip_silence(next, cx));
        })
    };
    let threshold_slider = {
        let model = model.clone();
        Slider::new("play-skip-db", skip.threshold_db, -60.0..=-30.0)
            .step(1.0)
            .size(SliderSize::S)
            .width(px(200.))
            .on_change(move |value, _, cx| {
                let mut next = model.read(cx).skip_silence;
                next.threshold_db = value;
                model.update(cx, |model, cx| model.set_skip_silence(next, cx));
            })
    };
    let length_slider = {
        let model = model.clone();
        Slider::new("play-skip-ms", skip.min_ms as f32, 200.0..=2000.0)
            .step(50.0)
            .size(SliderSize::S)
            .width(px(200.))
            .on_change(move |value, _, cx| {
                let mut next = model.read(cx).skip_silence;
                next.min_ms = value as u32;
                model.update(cx, |model, cx| model.set_skip_silence(next, cx));
            })
    };
    let eq_button = {
        let model = model.clone();
        Button::new("play-eq", "Ecualizador").tonal().icon("gauge").on_click(
            move |_, _, cx| {
                model.update(cx, |model, cx| {
                    model.dialogs.eq_open = true;
                    cx.notify();
                });
            },
        )
    };
    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child("Reproducción"))
        .child(pref_row(
            "pref-gapless",
            "Reproducción sin pausas",
            "Une una canción con la siguiente sin cortes.",
            gapless_switch,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(13.)).text_color(s.on_surface).child("Fundido entre canciones"))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(s.on_surface_variant)
                                .child(crate::playback::crossfade_label(crossfade_secs)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(crossfade_slider)
                        .child(
                            Button::new("play-xfade-off", "Apagar")
                                .text()
                                .disabled(crossfade_secs == 0)
                                .on_click({
                                    let model = model.clone();
                                    move |_, _, cx| model.update(cx, |model, cx| model.set_crossfade(0, cx))
                                }),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(s.on_surface_variant)
                        .child("No se aplica con velocidad distinta de 1× ni tras saltar manualmente."),
                ),
        )
        .child(pref_row(
            "pref-pitch",
            "Mantener el tono al cambiar la velocidad",
            "A otro tempo con el mismo tono.",
            pitch_switch,
        ))
        .child(pref_row(
            "pref-skip",
            "Omitir silencios largos",
            "Acorta las pausas del medio. No recorta el inicio ni el final de las canciones.",
            skip_switch,
        ))
        .when(skip.enabled, |column| {
            column
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(13.)).text_color(s.on_surface).child("Umbral"))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(s.on_surface_variant)
                                .child(format!("{} dB", skip.threshold_db as i32)),
                        ),
                )
                .child(threshold_slider)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(13.)).text_color(s.on_surface).child("Duración mínima"))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(s.on_surface_variant)
                                .child(format!("{} ms", skip.min_ms)),
                        ),
                )
                .child(length_slider)
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(eq_button)
                .child(
                    Button::new("play-eq-reset", "Restablecer")
                        .text()
                        .on_click({
                            let model = model.clone();
                            move |_, _, cx| model.update(cx, |model, cx| model.reset_eq(cx))
                        }),
                ),
        )
        .into_any_element()
}

/// "Ecualizador": ten bands, preamp, presets, headroom and reset. Horizontal sliders: the most
/// legible with mouse and keyboard. Every move is heard at once; the file is written shortly
/// after (see `Model::playback_changed`).
fn eq_dialog(model: &Entity<Model>, exit: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let eq = model.read(cx).eq;
    let detected = crate::eq::detect_preset(&eq.bands);
    let headroom_switch = {
        let model = model.clone();
        Switch::new("eq-headroom", eq.auto_headroom).on_toggle(move |on, _, cx| {
            let mut next = model.read(cx).eq;
            next.auto_headroom = on;
            model.update(cx, |model, cx| model.set_eq(next, cx));
        })
    };
    let mut presets = div().flex().flex_wrap().gap(px(8.));
    for (index, (preset, _)) in crate::eq::PRESETS.iter().enumerate() {
        let preset = *preset;
        let selected = detected == Some(preset);
        let model = model.clone();
        presets = presets.child(
            Chip::new(("eq-preset", index), crate::eq::preset_name(preset))
                .filter(selected)
                .on_click(move |_, _, cx| {
                    let bands = play_audio::EqSettings::preset(preset).bands;
                    model.update(cx, |model, cx| {
                        let mut next = model.eq;
                        next.enabled = true;
                        next.bands = bands;
                        model.set_eq(next, cx);
                    });
                }),
        );
    }
    let mut bands = div().flex().flex_col().gap(px(8.));
    for (index, freq) in play_audio::EQ_BAND_FREQUENCIES.iter().enumerate() {
        let gain = eq.bands[index];
        let slider = {
            let model = model.clone();
            Slider::new(("eq-band", index), gain, -12.0..=12.0)
                .centered()
                .step(0.5)
                .size(SliderSize::S)
                .width(px(220.))
                .on_change(move |value, _, cx| {
                    model.update(cx, |model, cx| {
                        let mut next = model.eq;
                        next.bands[index] = value;
                        model.set_eq(next, cx);
                    });
                })
        };
        bands = bands.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(64.))
                        .text_size(TEXT_LABEL)
                        .text_color(s.on_surface)
                        .child(freq_label(*freq)),
                )
                .child(slider)
                .child(
                    div()
                        .w(px(64.))
                        .text_right()
                        .text_size(TEXT_LABEL)
                        .text_color(s.on_surface_variant)
                        .child(crate::eq::db_label(gain)),
                ),
        );
    }
    let preamp = {
        let model = model.clone();
        Slider::new("eq-preamp", eq.preamp_db, -12.0..=12.0)
            .centered()
            .step(0.5)
            .size(SliderSize::S)
            .width(px(220.))
            .on_change(move |value, _, cx| {
                model.update(cx, |model, cx| {
                    let mut next = model.eq;
                    next.preamp_db = value;
                    model.set_eq(next, cx);
                });
            })
    };
    Dialog::new("eq")
        .exit(exit)
        .on_dismiss(dismiss(model))
        .icon(icon("gauge"))
        .title("Ecualizador")
        .width(px(520.))
        .child(
            div()
                .id("eq-scroll")
                .max_h(px(520.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(presets)
                .child(bands)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(div().text_size(px(13.)).text_color(s.on_surface).child("Preamp"))
                        .child(preamp)
                        .child(
                            div()
                                .w(px(64.))
                                .text_right()
                                .text_size(TEXT_LABEL)
                                .text_color(s.on_surface_variant)
                                .child(crate::eq::db_label(eq.preamp_db)),
                        ),
                )
                .child(pref_row(
                    "pref-headroom",
                    "Margen automático",
                    "Compensa los realces para no saturar.",
                    headroom_switch,
                )),
        )
        .action(
            Button::new("eq-reset", "Restablecer").on_click({
                let model = model.clone();
                move |_, _, cx| model.update(cx, |model, cx| model.reset_eq(cx))
            }),
        )
        .action(Button::new("eq-done", "Listo").filled().on_click(dismiss(model)))
        .into_any_element()
}

/// "31 Hz", "1 kHz": short labels for the ten EQ bands.
fn freq_label(freq: f64) -> String {
    if freq >= 1000.0 {
        let khz = freq / 1000.0;
        if (khz - khz.round()).abs() < 0.05 {
            format!("{} kHz", khz.round() as u32)
        } else {
            format!("{} kHz", format!("{khz:.1}").replace('.', ","))
        }
    } else if (freq - freq.round()).abs() < 0.05 {
        format!("{} Hz", freq.round() as u32)
    } else {
        format!("{} Hz", format!("{freq:.1}").replace('.', ","))
    }
}

/// Shows the folder with the log file in the file manager.
fn open_logs_folder() {
    let Some(folder) = crate::logging::log_path().and_then(|path| path.parent().map(|path| path.to_path_buf())) else {
        return;
    };
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    if let Err(err) = std::process::Command::new(opener).arg(&folder).spawn() {
        log::warn!("could not open {}: {err}", folder.display());
    }
}
