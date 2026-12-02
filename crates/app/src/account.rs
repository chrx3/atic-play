//! The YouTube Music account: whether there is a session, who it is, and the login window.
//!
//! The session itself is never touched here — [`play_account`] keeps it in the system keyring and
//! signs in through a separate window (`atic-play-login`). This module only carries the state the
//! rail and the account sheet show, and swaps the YouTube Music provider of the app's hub between
//! the signed-in client and the anonymous one.
//!
//! Nothing here ever logs a cookie.

use gpui::{
    AnyElement, AnyView, App, AppContext as _, Entity, FontWeight, ImageSource, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, StatefulInteractiveElement, Styled, StyledImage, div,
    img, px, prelude::FluentBuilder as _,
};
use gpui_m3::{
    Banner, Button, Dialog, Icon, IconButton, ListItem, LoadingIndicator, Scheme, TextAreaEvent, Theme,
    theme::{
        corner,
        type_scale::{BODY_MEDIUM, TITLE_MEDIUM, TypeScaleExt},
    },
};

use crate::covers::{ArtSize, CoverCache};
use crate::icons::icon;
use crate::model::{Load, LoadError, Model, ViewKind};
use crate::providers;
use play_provider::{AccountInfo, Hub, Provider, ProviderError, ProviderStatus};
use std::sync::Arc;

/// The account side of the app.
pub struct AccountState {
    /// Whether the provider with the account carries a session.
    pub signed_in: bool,
    /// Name, handle and photo, while they load.
    pub info: Load<AccountInfo>,
    /// The login window is open and the app is waiting for it.
    pub signing_in: bool,
    /// The session was there but YouTube rejected it: the UI offers the login again.
    pub expired: bool,
    /// The account sheet is open.
    pub menu_open: bool,
    /// The "Pegar cookies a mano" field is showing in the account sheet.
    pub paste_open: bool,
    /// The pasted cookies are being checked and saved.
    pub importing: bool,
    generation: u64,
}

impl Default for AccountState {
    fn default() -> Self {
        Self {
            signed_in: false,
            info: Load::Idle,
            signing_in: false,
            expired: false,
            menu_open: false,
            paste_open: false,
            importing: false,
            generation: 0,
        }
    }
}

impl Model {
    /// The provider that has the account (YouTube Music, or the fake catalog standing in for it).
    fn account_provider(&self) -> Option<Arc<dyn Provider>> {
        providers::account_provider(&self.hub)
    }

    /// Whether that provider carries a session that works. A provider only offers its library,
    /// likes and history while it does, so that is what tells.
    pub fn provider_signed_in(&self) -> bool {
        self.account_provider().is_some_and(|provider| {
            provider.status().is_connected() && provider.info().capabilities.library
        })
    }

    /// Whether the session was there but the service refused it.
    fn provider_rejected(&self) -> bool {
        self.account_provider()
            .is_some_and(|provider| provider.status() == ProviderStatus::Rejected)
    }

    /// Puts a new provider in the hub in place of the one with its id. Calls already running
    /// finish on the hub they started with; the next ones use this one.
    fn replace_provider(&mut self, provider: Arc<dyn Provider>) {
        self.hub = Arc::new(self.hub.replacing(provider));
    }

    /// Reads the session the provider already started with. Called once, when the app opens.
    pub fn start_account(&mut self, cx: &mut gpui::Context<Self>) {
        self.account.signed_in = self.provider_signed_in();
        self.account.expired = self.provider_rejected();
        if self.account.signed_in {
            self.refresh_account(cx);
            self.library_load_all(cx);
        } else if self.account.expired {
            // A rejected session is no use for playback either: carry on as an anonymous client.
            self.replace_provider(providers::anonymous_ytm("es", "CL"));
            self.say(
                "Tu sesión de YouTube Music venció. Inicia sesión de nuevo.",
                cx,
            );
        }
    }

    /// Asks who the account is. Without a session it just clears what was there.
    pub fn refresh_account(&mut self, cx: &mut gpui::Context<Self>) {
        let provider = match self.account_provider() {
            Some(provider) if self.provider_signed_in() => provider,
            _ => {
                self.account.signed_in = false;
                self.account.info = Load::Idle;
                cx.notify();
                return;
            }
        };
        self.account.generation += 1;
        let generation = self.account.generation;
        self.account.info = Load::Loading;
        cx.notify();
        let hub_used = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let info = cx.background_spawn(async move { provider.account() }).await;
            this.update(cx, |model, cx| {
                if model.account.generation != generation {
                    return;
                }
                model.account.info = match info {
                    Ok(info) => {
                        log::info!("account: signed in as «{}»", info.name);
                        Load::Ready(info)
                    }
                    Err(err) => {
                        model.session_error(&hub_used, &err, cx);
                        Load::Failed(err.into())
                    }
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Opens the login window (in the background) and, when it comes back with a session, swaps
    /// the app to the signed-in client and reloads everything that depends on the account.
    pub fn start_login(&mut self, cx: &mut gpui::Context<Self>) {
        if self.account.signing_in {
            return;
        }
        let is_ytm = self
            .account_provider()
            .is_some_and(|provider| provider.info().kind == providers::YTM_KIND);
        if !is_ytm {
            self.say(
                "Iniciar sesión necesita la fuente real de YouTube Music",
                cx,
            );
            return;
        }
        self.account.signing_in = true;
        self.close_account_sheet(cx);
        cx.notify();
        self.say("Esperando la ventana de Google…", cx);
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { play_account::run_login() })
                .await;
            this.update(cx, |model, cx| {
                model.account.signing_in = false;
                match answer {
                    Ok(Some(_session)) => {
                        // Only the fact that a session arrived is logged; the cookies never are.
                        log::info!("account: login finished with a session");
                        model.use_signed_source(cx);
                        model.say("Listo: ya estás dentro", cx);
                        // The login window is a helper with no Dock icon: give the focus back.
                        cx.activate(true);
                    }
                    Ok(None) => {
                        log::info!("account: the login window was closed");
                        model.say("No iniciaste sesión", cx);
                    }
                    Err(err) => {
                        log::warn!("account: the login window failed: {err}");
                        model.say(format!("No se pudo iniciar sesión: {err}"), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Forgets the session (keyring and the login window's data) and goes back to anonymous.
    pub fn logout(&mut self, cx: &mut gpui::Context<Self>) {
        self.close_account_sheet(cx);
        self.say("Cerrando sesión…", cx);
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { play_account::logout() })
                .await;
            this.update(cx, |model, cx| {
                match answer {
                    Ok(()) => {
                        log::info!("account: signed out");
                        model.say("Cerraste sesión", cx);
                    }
                    Err(err) => {
                        log::warn!("account: could not sign out: {err:#}");
                        model.say(
                            format!("No se pudo cerrar sesión del todo: {err:#}"),
                            cx,
                        );
                    }
                }
                model.use_anonymous_source(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Brings a fresh signed-in client in (after a login or a renewed session) and reloads the
    /// pages that were anonymous until now.
    pub fn use_signed_source(&mut self, cx: &mut gpui::Context<Self>) {
        self.replace_provider(providers::signed_ytm("es", "CL"));
        self.account.signed_in = self.provider_signed_in();
        self.account.expired = self.provider_rejected();
        self.account.info = Load::Idle;
        self.refresh_account(cx);
        self.library_load_all(cx);
        self.refresh_home(cx);
    }

    /// Drops the session from the app (the keyring is left alone) and goes back to the public
    /// catalog, so everything keeps working without an account.
    pub fn use_anonymous_source(&mut self, cx: &mut gpui::Context<Self>) {
        self.replace_provider(providers::anonymous_ytm("es", "CL"));
        self.account.signed_in = self.provider_signed_in();
        self.account.info = Load::Idle;
        self.account.expired = false;
        self.library_clear();
        // A server or a folder keeps its library when the account goes.
        if self.view.kind() == ViewKind::Library && !self.library_available() {
            self.go_home(cx);
        }
        self.library_sources_changed(cx);
        self.refresh_home(cx);
        cx.notify();
    }

    /// Watches for the session dying under us. YouTube answers
    /// [`ProviderError::SignedOut`] when the cookies expired; the app then goes anonymous and
    /// says so, once.
    ///
    /// It runs on the tick, so the pages that keep their own error — home, search, library — are
    /// covered in one place. The calls that report back to the model (likes, playlists, the
    /// account) go through [`Model::session_error`] directly.
    pub fn check_session(&mut self, cx: &mut gpui::Context<Self>) {
        if !self.account.signed_in || self.account.expired {
            return;
        }
        let search_lost = load_error(&self.search).is_some_and(LoadError::is_signed_out);
        if self.library_error().is_some_and(LoadError::is_signed_out)
            || load_error(&self.home).is_some_and(LoadError::is_signed_out)
            || search_lost
        {
            log::warn!("account: the session expired");
            let hub = self.hub.clone();
            self.session_error(&hub, &ProviderError::SignedOut, cx);
            if search_lost && self.view.kind() == ViewKind::Search {
                let query = self.query.clone();
                self.submit_query(query, cx);
            }
        }
    }

    /// Turns an error from an account call into the expired-session state, when that is what it
    /// is. Answers whether it was one.
    ///
    /// `from` is the hub the failed call was made with: an answer that comes back after the app
    /// already moved to another provider (a login that finished meanwhile) says nothing about the
    /// current session, since every swap makes a new hub. When the session really is gone, everything that depended on it is
    /// reset: the app goes back to the public catalog, the library is forgotten and the start page
    /// loads again, so the pages that held rejected cookies recover without a restart.
    pub fn session_error(
        &mut self,
        from: &Arc<Hub>,
        error: &ProviderError,
        cx: &mut gpui::Context<Self>,
    ) -> bool {
        if !error.is_signed_out() {
            return false;
        }
        if !Arc::ptr_eq(from, &self.hub) || self.account.expired {
            return true;
        }
        self.account.expired = true;
        self.account.signed_in = false;
        self.account.info = Load::Idle;
        self.replace_provider(providers::anonymous_ytm("es", "CL"));
        self.library_clear();
        // A server or a folder keeps its library when the account goes.
        if self.view.kind() == ViewKind::Library && !self.library_available() {
            self.go_home(cx);
        }
        self.library_sources_changed(cx);
        self.refresh_home(cx);
        self.say(
            "Tu sesión de YouTube Music venció. Inicia sesión de nuevo.",
            cx,
        );
        cx.notify();
        true
    }

    /// Saves the cookies pasted in the account sheet and signs in with them, when the login
    /// window cannot be used.
    pub fn import_pasted_cookies(&mut self, cx: &mut gpui::Context<Self>) {
        if self.account.importing {
            return;
        }
        let text = self.dialogs.cookies.read(cx).text().to_string();
        if text.trim().is_empty() {
            self.dialogs.cookies.update(cx, |area, cx| {
                area.set_error(Some("Pega primero las cookies".into()), cx)
            });
            return;
        }
        self.account.importing = true;
        self.dialogs
            .cookies
            .update(cx, |area, cx| area.set_error(None, cx));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { play_account::import_cookies(&text) })
                .await;
            this.update(cx, |model, cx| {
                model.account.importing = false;
                match answer {
                    Ok(_session) => {
                        // Only the fact is logged; neither the cookies nor the error text are.
                        log::info!("account: session saved from pasted cookies");
                        model.close_cookie_paste(cx);
                        model.use_signed_source(cx);
                        if model.account.signed_in {
                            model.account.menu_open = false;
                            model.say("Listo: ya estás dentro", cx);
                        } else {
                            model.say("YouTube Music no aceptó esas cookies", cx);
                        }
                    }
                    Err(err) => {
                        log::warn!("account: the pasted cookies were not accepted");
                        let message = err.to_string();
                        model
                            .dialogs
                            .cookies
                            .update(cx, |area, cx| area.set_error(Some(message.into()), cx));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Hides the paste field and forgets what was typed in it.
    pub fn close_cookie_paste(&mut self, cx: &mut gpui::Context<Self>) {
        self.account.paste_open = false;
        self.dialogs.cookies.update(cx, |area, cx| {
            area.clear(cx);
            area.set_error(None, cx);
        });
        cx.notify();
    }

    /// Wires the paste field: Enter saves, Escape puts it away. Called once from [`Model::new`].
    pub fn watch_cookie_field(&mut self, cx: &mut gpui::Context<Self>) {
        let area = self.dialogs.cookies.clone();
        cx.subscribe(&area, |model, _, event: &TextAreaEvent, cx| match event {
            TextAreaEvent::Submit(_) => model.import_pasted_cookies(cx),
            TextAreaEvent::Cancelled => model.close_cookie_paste(cx),
            _ => {}
        })
        .detach();
    }
}

/// The message of a failed load, when it failed.
fn load_error(load: &Load<impl Sized>) -> Option<&LoadError> {
    match load {
        Load::Failed(error) => Some(error),
        _ => None,
    }
}

// ---------------------------------------------------------------- the rail button

/// The avatar at the bottom of the rail: the account photo, the first letter of its name, or the
/// "Iniciar sesión" button when there is no session.
pub fn rail_button(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let (signed_in, signing_in, photo, name, dark, expired) = {
        let model = model.read(cx);
        (
            model.account.signed_in,
            model.account.signing_in,
            match &model.account.info {
                Load::Ready(info) => info.photo.clone(),
                _ => None,
            },
            match &model.account.info {
                Load::Ready(info) => Some(info.name.clone()),
                _ => None,
            },
            model.dark,
            model.account.expired,
        )
    };
    let s = *Theme::of(cx);

    if !signed_in {
        let login = model.clone();
        return div()
            .flex()
            .flex_col()
            .items_center()
            .pb(px(10.))
            .child(
                IconButton::new("rail-login", icon("account"))
                    .tonal()
                    .size(px(44.))
                    .tooltip(if expired {
                        "Iniciar sesión de nuevo"
                    } else {
                        "Iniciar sesión"
                    })
                    .on_click(move |_, _, cx| login.update(cx, |model, cx| model.start_login(cx))),
            )
            .child(
                div()
                    .pt(px(4.))
                    .text_size(px(10.))
                    .text_color(if expired { s.error } else { s.on_surface_variant })
                    .child(if expired { "Vencida" } else { "Entrar" }),
            )
            .into_any_element();
    }

    if signing_in {
        return div()
            .pb(px(10.))
            .child(
                div()
                    .size(px(44.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(LoadingIndicator::new().size(px(22.))),
            )
            .into_any_element();
    }

    let image = cover_thumb(model, photo.as_deref(), cx);
    let initial = name
        .as_deref()
        .and_then(|name| name.trim().chars().next())
        .map(|first| first.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string());
    let avatar = match image {
        Some(image) => img(ImageSource::Render(image))
            .size(px(36.))
            .rounded(px(18.))
            .object_fit(ObjectFit::Cover)
            .into_any_element(),
        None => div()
            .size(px(36.))
            .rounded(px(18.))
            .bg(if dark {
                s.secondary_container
            } else {
                s.primary_container
            })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(15.))
            .font_weight(FontWeight(600.))
            .text_color(if dark {
                s.on_secondary_container
            } else {
                s.on_primary_container
            })
            .child(initial)
            .into_any_element(),
    };

    let open = model.clone();
    div()
        .id("rail-account")
        .relative()
        .pb(px(10.))
        .cursor_pointer()
        .on_click(move |_, _, cx| {
            open.update(cx, |model, cx| {
                model.account.menu_open = true;
                cx.notify();
            })
        })
        .child(div().p(px(4.)).child(avatar))
        .when(expired, |d| {
            d.child(
                div()
                    .absolute()
                    .bottom(px(8.))
                    .right(px(2.))
                    .size(px(10.))
                    .rounded(px(5.))
                    .bg(s.error),
            )
        })
        .into_any_element()
}

/// The account photo through the cover cache, so it is downloaded and decoded like any other art.
fn cover_thumb(
    model: &Entity<Model>,
    url: Option<&str>,
    cx: &mut App,
) -> Option<std::sync::Arc<gpui::RenderImage>> {
    let covers: Entity<CoverCache> = model.read(cx).covers.clone();
    if let Some(image) = covers.read(cx).peek_size(url, ArtSize::Thumb) {
        return Some(image);
    }
    covers.update(cx, |covers, cx| {
        covers.image_size(url, ArtSize::Thumb, cx)
    })
}

// ---------------------------------------------------------------- the account sheet

/// The small sheet behind the avatar: who is signed in, and the way out.
pub fn dialog(model: &Entity<Model>, cx: &mut App) -> Option<AnyElement> {
    let (open, signed_in, info, signing_in, expired, paste_open, importing, cookies) = {
        let model = model.read(cx);
        (
            model.account.menu_open,
            model.account.signed_in,
            model.account.info.clone(),
            model.account.signing_in,
            model.account.expired,
            model.account.paste_open,
            model.account.importing,
            model.dialogs.cookies.clone(),
        )
    };
    if !open {
        return None;
    }
    let s = *Theme::of(cx);

    let header = match (&info, signed_in) {
        (Load::Ready(info), true) => {
            let image = cover_thumb(model, info.photo.as_deref(), cx);
            let initial = info
                .name
                .trim()
                .chars()
                .next()
                .map(|first| first.to_uppercase().to_string())
                .unwrap_or_else(|| "?".into());
            let art = match image {
                Some(image) => img(ImageSource::Render(image))
                    .size(px(56.))
                    .rounded(corner::XL)
                    .object_fit(ObjectFit::Cover)
                    .into_any_element(),
                None => div()
                    .size(px(56.))
                    .rounded(corner::XL)
                    .bg(s.primary_container)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(22.))
                    .text_color(s.on_primary_container)
                    .child(initial)
                    .into_any_element(),
            };
            div()
                .flex()
                .items_center()
                .gap(px(14.))
                .child(art)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .type_emphasized(TITLE_MEDIUM)
                                .child(crate::ellipsis::ellipsis(info.name.clone())),
                        )
                        .child(
                            div()
                                .type_style(BODY_MEDIUM)
                                .text_color(s.on_surface_variant)
                                .child(crate::ellipsis::ellipsis(
                                    info.handle
                                        .clone()
                                        .unwrap_or_else(|| "YouTube Music".into()),
                                )),
                        ),
                )
                .into_any_element()
        }
        (Load::Loading, true) => div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(LoadingIndicator::new().size(px(20.)))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(s.on_surface_variant)
                    .child("Viendo tu cuenta…"),
            )
            .into_any_element(),
        (Load::Failed(error), true) if !error.is_signed_out() => div()
            .text_size(px(13.))
            .text_color(s.on_surface_variant)
            .child(format!("No se pudo leer tu cuenta: {error}"))
            .into_any_element(),
        _ => div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(div().type_emphasized(TITLE_MEDIUM).child(if expired {
                "Tu sesión venció"
            } else {
                "Sin cuenta"
            }))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(s.on_surface_variant)
                    .child(if expired {
                        "Vuelve a iniciar sesión para tener tus Me gusta, tus listas y tu historial."
                    } else {
                        "Inicia sesión para tener tus Me gusta, tus listas y tu historial."
                    }),
            )
            .into_any_element(),
    };

    let login = {
        let model = model.clone();
        Button::new(
            "account-login",
            if expired {
                "Iniciar sesión de nuevo"
            } else {
                "Iniciar sesión"
            },
        )
        .filled()
        .when(signing_in, |button| button.disabled(true))
        .on_click(move |_, _, cx| {
            model.update(cx, |model, cx| model.start_login(cx));
        })
    };
    let logout = {
        let model = model.clone();
        Button::new("account-logout", "Cerrar sesión")
            .text()
            .on_click(move |_, _, cx| {
                model.update(cx, |model, cx| model.logout(cx));
            })
    };
    let close = Button::new("account-close", "Listo")
        .tonal()
        .on_click(close_sheet(model));
    // The way out when Google does not let the login window in: the cookies of a signed-in
    // browser, pasted here.
    let paste = (!signed_in || expired).then(|| {
        let toggle = {
            let model = model.clone();
            Button::new(
                "account-paste-toggle",
                if paste_open {
                    "Ocultar cookies"
                } else {
                    "Pegar cookies a mano"
                },
            )
            .text()
            .on_click(move |_, _, cx| {
                model.update(cx, |model, cx| {
                    if model.account.paste_open {
                        model.close_cookie_paste(cx);
                    } else {
                        model.account.paste_open = true;
                        cx.notify();
                    }
                });
            })
        };
        let mut block = div().flex().flex_col().gap(px(8.)).child(toggle);
        if paste_open {
            let save = {
                let model = model.clone();
                Button::new(
                    "account-paste-save",
                    if importing { "Guardando…" } else { "Guardar sesión" },
                )
                .tonal()
                .when(importing, |button| button.disabled(true))
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| model.import_pasted_cookies(cx));
                })
            };
            block = block
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(s.on_surface_variant)
                        .child(
                            "Pega la cabecera Cookie de una sesión abierta en tu navegador, un archivo cookies.txt o el JSON de una extensión.",
                        ),
                )
                .child(AnyView::from(cookies))
                .child(div().flex().justify_end().child(save));
        }
        block
    });

    // The destinations that used to live in the actions row, as rows of the body.
    let nav = {
        let sources = {
            let model = model.clone();
            ListItem::new("account-sources", "Fuentes")
                .leading(Icon::new("plug").size(px(20.)).color(s.on_surface_variant))
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| model.open_sources(cx));
                })
        };
        let shortcuts = {
            let model = model.clone();
            ListItem::new("account-shortcuts", "Atajos")
                .leading(Icon::new("command").size(px(20.)).color(s.on_surface_variant))
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| {
                        model.close_account_sheet(cx);
                        model.dialogs.shortcuts = true;
                        cx.notify();
                    });
                })
        };
        // Without the macOS menu bar these two have no other way in.
        let app_links: Option<AnyElement> = (!cfg!(target_os = "macos")).then(|| {
            let preferences = {
                let model = model.clone();
                ListItem::new("account-preferences", "Preferencias")
                    .leading(Icon::new("gear").size(px(20.)).color(s.on_surface_variant))
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.close_account_sheet(cx);
                            model.open_preferences(cx);
                        });
                    })
            };
            let about = {
                let model = model.clone();
                ListItem::new("account-about", "Acerca de")
                    .leading(Icon::new("spark").size(px(20.)).color(s.on_surface_variant))
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.close_account_sheet(cx);
                            model.dialogs.about = true;
                            cx.notify();
                        });
                    })
            };
            div()
                .flex()
                .flex_col()
                .child(preferences)
                .child(about)
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .child(sources)
            .child(shortcuts)
            .when_some(app_links, |nav, links| nav.child(links))
            .into_any_element()
    };

    let mut dialog = Dialog::new("account-sheet")
        .on_dismiss(close_sheet(model))
        .icon(icon("account"))
        .title("Tu cuenta")
        .width(px(420.))
        .child(header)
        .child(
            div()
                .text_size(px(12.))
                .text_color(s.on_surface_variant)
                .child(if signed_in {
                    if cfg!(target_os = "macos") {
                        "Tu sesión queda en un archivo privado de Atic Play en tu Mac."
                    } else {
                        "Tu sesión vive en el llavero del sistema, no en un archivo de Atic Play."
                    }
                } else {
                    "Con una cuenta tienes Me gusta, tus listas y tu historial."
                }),
        )
        .child(nav)
        .when_some(paste, |dialog, paste| dialog.child(paste))
        .action(close);
    if signed_in {
        dialog = dialog.action(logout);
    }
    if !signed_in || expired {
        dialog = dialog.action(login);
    }
    Some(dialog.into_any_element())
}

/// Puts the account sheet away: the "Listo" button, a click outside and Escape.
pub fn close_sheet(
    model: &Entity<Model>,
) -> impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static {
    let model = model.clone();
    move |_, _, cx| {
        model.update(cx, |model, cx| model.close_account_sheet(cx));
    }
}

impl Model {
    /// Closes the account sheet, and the paste field with it.
    pub fn close_account_sheet(&mut self, cx: &mut gpui::Context<Self>) {
        self.account.menu_open = false;
        if self.account.paste_open {
            self.close_cookie_paste(cx);
        }
        cx.notify();
    }
}

// ---------------------------------------------------------------- the banner

/// The thin line under the top bar when the session died, with the way to fix it.
pub fn banner(model: &Entity<Model>, s: &Scheme, cx: &mut App) -> Option<AnyElement> {
    let visible = {
        let model = model.read(cx);
        model.account.expired && !model.account.signing_in
    };
    if !visible {
        return None;
    }
    let _ = s;
    let model2 = model.clone();
    Some(
        div()
            .mx(px(20.))
            .mt(px(8.))
            .child(
                Banner::new("session-expired")
                    .warning()
                    .icon("alert")
                    .text("Tu sesión de YouTube Music venció. Sigues escuchando como invitado.")
                    .action(
                        Button::new("session-login", "Iniciar sesión de nuevo")
                            .tonal()
                            .on_click(move |_, _, cx| {
                                model2.update(cx, |model, cx| model.start_login(cx));
                            }),
                    ),
            )
            .into_any_element(),
    )
}
