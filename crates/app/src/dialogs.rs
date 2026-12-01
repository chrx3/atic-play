//! The small dialogs of the app: the menu of a song, "agregar a lista" and the keyboard
//! shortcut reference.
//!
//! All of them are rendered from one place — the [`Dialogs`] state of the model — so a dialog is
//! never left open behind a page change and only one is up at a time.

use gpui::{
    AnyElement, AnyView, App, AppContext as _, ClickEvent, Context, Entity, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
    WindowAppearance, div, prelude::FluentBuilder as _, px,
};
use gpui_m3::{
    Button, ChoiceRow, Dialog, Icon, ListItem, MotionSettings, Segment, SegmentedButtons, SliderSize,
    Slider, Switch, TextArea, TextField, Theme,
    theme::{
        type_scale::{LABEL_MEDIUM, TypeScaleExt},
    },
};

use crate::icons::icon;
use crate::library::{LibTab, Support};
use crate::lyrics_view;
use crate::model::{Load, Model};
use crate::output;
use crate::settings;
use crate::sources;
use play_provider::{Track, ids};

/// What is open, if anything.
pub struct Dialogs {
    /// The menu of one song.
    pub song: Option<Track>,
    /// "Agregar a lista" for one song.
    pub add: Option<Track>,
    /// The keyboard shortcut reference.
    pub shortcuts: bool,
    /// "Acerca de Atic Play".
    pub about: bool,
    /// Preferencias (tema, movimiento, registros).
    pub preferences: bool,
    /// The name of the playlist being created.
    pub text: Entity<TextField>,
    /// The cookies pasted by hand in the account sheet.
    pub cookies: Entity<TextArea>,
}

impl Dialogs {
    pub fn new(cx: &mut Context<Model>) -> Self {
        let text = cx.new(|cx| {
            TextField::new(cx)
                .placeholder("Nombre de la lista")
                .label("Nueva lista")
        });
        let cookies = cx.new(|cx| {
            TextArea::new(cx)
                .placeholder("Cookie: SID=…; HSID=…")
                .min_rows(3)
                .max_height(px(140.))
        });
        Self {
            song: None,
            add: None,
            shortcuts: false,
            about: false,
            preferences: false,
            text,
            cookies,
        }
    }

    pub fn close(&mut self, cx: &mut Context<Model>) {
        self.song = None;
        self.add = None;
        self.shortcuts = false;
        self.about = false;
        self.preferences = false;
        cx.notify();
    }
}

impl Model {
    /// Opens the menu of `track` (the "⋮" of a row).
    pub fn open_song_menu(&mut self, track: Track, cx: &mut Context<Model>) {
        self.dialogs.add = None;
        self.dialogs.shortcuts = false;
        self.dialogs.song = Some(track);
        cx.notify();
    }

    /// Opens "agregar a lista" for `track`, and makes sure the playlists are on their way.
    pub fn open_add_to_playlist(&mut self, track: Track, cx: &mut Context<Model>) {
        self.dialogs.song = None;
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
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            entity.update(cx, |model, cx| model.open_song_menu(track.clone(), cx));
        })
        .into_any_element()
}

/// Every dialog that is open, as one element for the shell to place over the window.
pub fn render(model: &Entity<Model>, cx: &mut App) -> Option<AnyElement> {
    let (song, add, shortcuts, about, preferences, sources) = {
        let model = model.read(cx);
        (
            model.dialogs.song.clone(),
            model.dialogs.add.clone(),
            model.dialogs.shortcuts,
            model.dialogs.about,
            model.dialogs.preferences,
            model.sources.open,
        )
    };
    if sources {
        return Some(crate::sources_ui::dialog(model, cx));
    }
    if about {
        return Some(about_dialog(model, cx));
    }
    if preferences {
        return Some(preferences_dialog(model, cx));
    }
    if shortcuts {
        return Some(shortcuts_dialog(model, cx));
    }
    if let Some(track) = add {
        return Some(add_dialog(model, track, cx));
    }
    if let Some(track) = song {
        return Some(song_dialog(model, track, cx));
    }
    None
}

fn dismiss(model: &Entity<Model>) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let model = model.clone();
    move |_, _, cx| {
        model.update(cx, |model, cx| model.dialogs.close(cx));
    }
}

/// "Me gusta / Agregar a lista / a la cola" for one song.
fn song_dialog(model: &Entity<Model>, track: Track, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (liked, support) = {
        let model = model.read(cx);
        (model.is_liked(&track.id), model.write_support(&track.id))
    };
    // What the source of the song cannot do is not offered.
    let signed_in = support == Support::Yes;
    let writable = support != Support::No;
    let subtitle = track.subtitle();

    let like = {
        let entity = model.clone();
        let track2 = track.clone();
        ListItem::new("song-like", if liked { "Quitar de Me gusta" } else { "Me gusta" })
            .leading(
                Icon::new(icon(if liked { "heart-filled" } else { "heart" }))
                    .size(px(20.))
                    .color(if liked { s.primary } else { s.on_surface_variant }),
            )
            .subtitle(if signed_in {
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
        ListItem::new("song-add", "Agregar a lista")
            .leading(
                Icon::new(icon("queue"))
                    .size(px(20.))
                    .color(s.on_surface_variant),
            )
            .subtitle(if signed_in {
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
        ListItem::new("song-play", "Reproducir ahora")
            .leading(
                Icon::new(icon("play"))
                    .size(px(20.))
                    .color(s.on_surface_variant),
            )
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
        ListItem::new("song-next", "Reproducir a continuación")
            .leading(
                Icon::new(icon("next"))
                    .size(px(20.))
                    .color(s.on_surface_variant),
            )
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
        ListItem::new("song-queue", "Agregar a la cola")
            .leading(
                Icon::new("plus")
                    .size(px(20.))
                    .color(s.on_surface_variant),
            )
            .on_click(move |_, _, cx| {
                let track2 = track2.clone();
                entity.update(cx, |model, cx| {
                    model.dialogs.close(cx);
                    model.add_to_queue(track2, cx);
                });
            })
    };

    Dialog::new("song-menu")
        .on_dismiss(dismiss(model))
        .icon(icon("music"))
        .title(track.title.clone())
        .width(px(430.))
        .child(
            div()
                .text_size(px(13.))
                .text_color(s.on_surface_variant)
                .child(subtitle),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .rounded(px(20.))
                .bg(s.surface_container)
                .p(px(4.))
                .when(writable, |list| list.child(like).child(add))
                .child(play)
                .child(play_next)
                .child(to_queue),
        )
        .action(
            Button::new("song-close", "Cerrar").on_click(dismiss(model)),
        )
        .into_any_element()
}

/// The playlists of the source the song belongs to, plus a new one.
fn add_dialog(model: &Entity<Model>, track: Track, cx: &mut App) -> AnyElement {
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
        Button::new("add-create", "Crear y agregar")
            .filled()
            .on_click(move |_, _, cx| {
                let title = field.read(cx).text().to_string();
                let track2 = track2.clone();
                entity.update(cx, |model, cx| {
                    model.create_playlist_with(title.clone(), track2.clone(), cx)
                });
            })
    };

    Dialog::new("add-to-playlist")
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
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .pt(px(6.))
                .child(
                    div()
                        .type_style(LABEL_MEDIUM)
                        .text_color(s.on_surface_variant)
                        .child("NUEVA LISTA"),
                )
                .child(AnyView::from(field)),
        )
        .action(Button::new("add-close", "Cancelar").on_click(dismiss(model)))
        .action(create)
        .into_any_element()
}

/// The shortcut reference: the same list the bindings are built from.
fn shortcuts_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let mut rows = div().flex().flex_col().gap(px(2.));
    for (index, (keys, what)) in crate::shortcuts::BINDINGS.iter().enumerate() {
        rows = rows.child(
            ListItem::new(("shortcut", index), *what)
                .trailing(
                    div()
                        .flex()
                        .gap(px(6.))
                        .children(keys.split('+').map(|key| {
                            div()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(8.))
                                .bg(s.surface_container_high)
                                .text_size(px(11.5))
                                .text_color(s.on_surface)
                                .child(key.trim().to_string())
                        })),
                ),
        );
    }
    Dialog::new("shortcuts")
        .on_dismiss(dismiss(model))
        .icon(icon("music"))
        .title("Atajos de teclado")
        .width(px(470.))
        .child(
            div()
                .text_size(px(12.5))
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
        .action(Button::new("shortcuts-close", "Listo").on_click(dismiss(model)))
        .into_any_element()
}

/// "Acerca de Atic Play": name, version, licence and what it is built with.
fn about_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let version = env!("CARGO_PKG_VERSION");
    let row = |label: &'static str, value: String| {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .py(px(4.))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(s.on_surface_variant)
                    .child(label),
            )
            .child(div().text_size(px(12.5)).text_color(s.on_surface).child(value))
    };
    Dialog::new("about")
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
                .child(row("Versión", version.to_string()))
                .child(row("Hecho con", "Rust, GPUI y gpui-m3".into()))
                .child(row("Letras", "LRCLIB".into()))
                .child(row("Licencia", "MIT OR Apache-2.0".into())),
        )
        .child(
            div()
                .mt(px(10.))
                .text_size(px(11.5))
                .text_color(s.on_surface_variant)
                .child("Proyecto personal, no afiliado a Google ni a YouTube."),
        )
        .action(Button::new("about-close", "Cerrar").on_click(dismiss(model)))
        .into_any_element()
}

/// Preferencias: the theme (and going back to the system), less movement, and the logs.
fn preferences_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let saved = settings::dark();
    let selected = match saved {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    let reduced = settings::reduced_motion();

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

    Dialog::new("preferences")
        .on_dismiss(dismiss(model))
        .icon(icon("settings"))
        .title("Preferencias")
        .width(px(460.))
        .child(
            div()
                .id("preferences-scroll")
                .max_h(px(500.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(16.))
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
                .child(lyrics_block(model, cx))
                .child(audio_block(model, cx))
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
                        .child(Button::new("preferences-logs", "Abrir carpeta").on_click(|_, _, _| {
                            open_logs_folder()
                        })),
                ),
        )
        .action(Button::new("preferences-close", "Listo").on_click(dismiss(model)))
        .into_any_element()
}

/// A title with what it does under it, and its control at the end. The texts shrink with the
/// dialog (and the help wraps in the room that is left) while the control keeps its size, so a
/// long help never pushes the switch out of the dialog.
fn pref_row(s: &gpui_m3::Scheme, title: &'static str, help: &'static str, control: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().text_size(px(13.)).text_color(s.on_surface).child(title))
                .child(div().text_size(px(11.5)).text_color(s.on_surface_variant).child(help)),
        )
        .child(div().flex_shrink_0().child(control))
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
                &s,
                "Mostrar Atic Play en la barra de menú",
                "Pausa, cambia de canción y vuelve a la ventana.",
                toggle("menubar-icon", prefs.show_icon, |prefs, on| prefs.show_icon = on),
            ))
            .child(pref_row(
                &s,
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
        .child(pref_row(&s, "Ahorrar datos", "Pide menos calidad para gastar menos datos.", saver))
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
            &s,
            "Probar la siguiente fuente si falla",
            "Si una fuente no puede sonar la canción, se intenta con la que sigue.",
            fallback,
        ))
        // Without an engine there is no sound to send anywhere.
        .when(engine_ready, |block| {
            block
                .child(output_picker(model, &s, rows, listing))
                .child(pref_row(
                    &s,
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
