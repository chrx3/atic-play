//! Biblioteca: what a source saved — Me gusta, listas, álbumes, artistas and historial.
//!
//! The data and the page live here, but the rows and the cards are the ones from
//! [`crate::page`]: the library is another way of walking the same catalog, not another look.
//!
//! Every source that has a library keeps its own lists, and every list loads on its own, so
//! opening a tab never waits for the other four. The chips over the tabs pick which source the
//! page shows; the hearts and the playlists of a song always go to the source that owns it, not
//! to the one on screen.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext as _, ClickEvent, Context, Entity, IntoElement, ParentElement,
    SharedString, Styled, Window, div, px, prelude::FluentBuilder as _,
};
use gpui_m3::{
    Chip, Scheme, Segment, SegmentedButtons,
    theme::{
        alpha,
        type_scale::{BODY_MEDIUM, HEADLINE_SMALL, TypeScaleExt},
    },
};

use crate::icons::icon;
use crate::model::{Load, LoadError, Model, ViewKind};
use crate::page::{Page, error_block, heading, loading_block};
use crate::providers;
use crate::settings;
use crate::sources::KIND_SUBSONIC;
use play_provider::{
    AlbumCard, ArtistCard, Capabilities, PlaylistCard, ProviderInfo, Track, ids,
};

/// Whether the provider that owns a song lets the user like it or save it in a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Yes,
    /// It could, with a session: the control shows and asks for the login.
    NeedsLogin,
    /// It cannot: the control is not shown.
    No,
}

/// The tabs, in the order the segmented buttons show them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibTab {
    #[default]
    Liked = 0,
    Playlists = 1,
    Albums = 2,
    Artists = 3,
    History = 4,
}

impl LibTab {
    pub const ALL: [LibTab; 5] = [
        LibTab::Liked,
        LibTab::Playlists,
        LibTab::Albums,
        LibTab::Artists,
        LibTab::History,
    ];

    pub fn label(self) -> &'static str {
        match self {
            LibTab::Liked => "Me gusta",
            LibTab::Playlists => "Listas",
            LibTab::Albums => "Álbumes",
            LibTab::Artists => "Artistas",
            LibTab::History => "Historial",
        }
    }

    pub fn from_index(index: usize) -> LibTab {
        Self::ALL.get(index).copied().unwrap_or(LibTab::Liked)
    }

    /// `library:listas`, used by `ATIC_PLAY_OPEN=library:<tab>`.
    pub fn from_name(name: &str) -> Option<LibTab> {
        let name = name.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|tab| {
            tab.label().to_ascii_lowercase() == name
                || match tab {
                    LibTab::Liked => matches!(name.as_str(), "liked" | "me-gusta" | "megusta"),
                    LibTab::Playlists => matches!(name.as_str(), "lists" | "playlists" | "listas"),
                    LibTab::Albums => matches!(name.as_str(), "albums" | "albumes" | "álbumes"),
                    LibTab::Artists => matches!(name.as_str(), "artists" | "artistas"),
                    LibTab::History => matches!(name.as_str(), "history" | "historial"),
                }
        })
    }
}

/// The source the Biblioteca shows: the one the user chose while it still has a library, else the
/// first one in the order of the hub.
pub fn pick_source<'a>(available: &'a [String], chosen: Option<&str>) -> Option<&'a str> {
    chosen
        .and_then(|chosen| available.iter().find(|id| id.as_str() == chosen))
        .or_else(|| available.first())
        .map(String::as_str)
}

/// The tab to show for a source: the history only exists where the source keeps one.
pub fn tab_for(tab: LibTab, capabilities: &Capabilities) -> LibTab {
    if tab == LibTab::History && !capabilities.history {
        LibTab::Liked
    } else {
        tab
    }
}

/// What the first tab is called: a folder has no likes, it has every song, and a server calls
/// them favourites.
pub fn liked_label_for(info: &ProviderInfo) -> &'static str {
    if providers::is_local(info) {
        "Canciones"
    } else if info.kind == KIND_SUBSONIC {
        "Favoritos"
    } else {
        LibTab::Liked.label()
    }
}

/// The five lists of one source, loaded lazily and kept.
#[derive(Clone)]
pub struct SourceLists {
    pub liked: Load<Arc<Vec<Track>>>,
    pub playlists: Load<Arc<Vec<PlaylistCard>>>,
    pub albums: Load<Arc<Vec<AlbumCard>>>,
    pub artists: Load<Arc<Vec<ArtistCard>>>,
    pub history: Load<Arc<Vec<Track>>>,
}

impl Default for SourceLists {
    fn default() -> Self {
        Self {
            liked: Load::Idle,
            playlists: Load::Idle,
            albums: Load::Idle,
            artists: Load::Idle,
            history: Load::Idle,
        }
    }
}

impl SourceLists {
    /// The state behind one tab, without its contents.
    fn state(&self, tab: LibTab) -> LoadState<'_> {
        match tab {
            LibTab::Liked => state_of(&self.liked),
            LibTab::Playlists => state_of(&self.playlists),
            LibTab::Albums => state_of(&self.albums),
            LibTab::Artists => state_of(&self.artists),
            LibTab::History => state_of(&self.history),
        }
    }

    fn loading(&mut self, tab: LibTab) {
        match tab {
            LibTab::Liked => self.liked = Load::Loading,
            LibTab::Playlists => self.playlists = Load::Loading,
            LibTab::Albums => self.albums = Load::Loading,
            LibTab::Artists => self.artists = Load::Loading,
            LibTab::History => self.history = Load::Loading,
        }
    }

    fn failed(&mut self, tab: LibTab, error: LoadError) {
        match tab {
            LibTab::Liked => self.liked = Load::Failed(error),
            LibTab::Playlists => self.playlists = Load::Failed(error),
            LibTab::Albums => self.albums = Load::Failed(error),
            LibTab::Artists => self.artists = Load::Failed(error),
            LibTab::History => self.history = Load::Failed(error),
        }
    }

    fn ready(&mut self, loaded: Loaded) {
        match loaded {
            Loaded::Liked(list) => self.liked = Load::Ready(Arc::new(list)),
            Loaded::Playlists(list) => self.playlists = Load::Ready(Arc::new(list)),
            Loaded::Albums(list) => self.albums = Load::Ready(Arc::new(list)),
            Loaded::Artists(list) => self.artists = Load::Ready(Arc::new(list)),
            Loaded::History(list) => self.history = Load::Ready(Arc::new(list)),
        }
    }

    /// The first error among the lists, if any failed.
    fn first_error(&self) -> Option<&LoadError> {
        LibTab::ALL.into_iter().find_map(|tab| self.state(tab).message())
    }
}

/// Everything the library page needs: which tab and which source are up, and what each source
/// has loaded so far.
pub struct Library {
    pub tab: LibTab,
    /// The source the user picked with the chips (kept in the settings); `None` is the first one.
    chosen: Option<String>,
    lists: HashMap<String, SourceLists>,
    /// The request each list is waiting for, so an answer that was overtaken is dropped.
    latest: HashMap<(String, usize), u64>,
    /// Never goes back, not even when the lists are forgotten: an answer to a request made before
    /// could not match a newer one.
    counter: u64,
}

impl Default for Library {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Library {
    /// The newest liked songs of every source that has them loaded, at most `per_source` each:
    /// what the home page starts its recommendations from.
    pub fn liked_songs(&self, per_source: usize) -> Vec<Track> {
        self.lists
            .values()
            .filter_map(|lists| lists.liked.ready())
            .flat_map(|list| list.iter().take(per_source).cloned())
            .collect()
    }

    pub fn new(chosen: Option<String>) -> Self {
        Self {
            tab: LibTab::Liked,
            chosen,
            lists: HashMap::new(),
            latest: HashMap::new(),
            counter: 0,
        }
    }

    pub fn lists(&self, source: &str) -> Option<&SourceLists> {
        self.lists.get(source)
    }

    /// Forgets what a source loaded, and the requests still on their way for it.
    fn forget(&mut self, source: &str) {
        self.lists.remove(source);
        self.latest.retain(|(id, _), _| id != source);
    }

    /// Whether the list of `tab` of `source` has never been asked for.
    fn is_idle(&self, source: &str, tab: LibTab) -> bool {
        self.lists.get(source).is_none_or(|lists| lists.state(tab).is_idle())
    }

    /// Whether the heart may change the liked songs of the source that owns `track_id` right now:
    /// only once that list is loaded. Before that the heart starts the load and says so instead
    /// of changing nothing (see [`Model::toggle_like`]).
    pub fn liked_ready(&self, track_id: &str) -> bool {
        ids::provider_of(track_id)
            .and_then(|owner| self.lists.get(owner))
            .and_then(|lists| lists.liked.ready())
            .is_some()
    }
}

/// [`Load`] without the value, so the five lists can be asked in one match.
#[derive(Clone, Copy)]
enum LoadState<'a> {
    Idle,
    Loading,
    Ready,
    Failed(&'a LoadError),
}

impl<'a> LoadState<'a> {
    fn is_idle(self) -> bool {
        matches!(self, LoadState::Idle)
    }

    fn is_settled(self) -> bool {
        !matches!(self, LoadState::Idle | LoadState::Loading)
    }

    fn message(self) -> Option<&'a LoadError> {
        match self {
            LoadState::Failed(error) => Some(error),
            _ => None,
        }
    }
}

fn state_of<T>(load: &Load<T>) -> LoadState<'_> {
    match load {
        Load::Idle => LoadState::Idle,
        Load::Loading => LoadState::Loading,
        Load::Ready(_) => LoadState::Ready,
        Load::Failed(error) => LoadState::Failed(error),
    }
}

/// What one background load came back with.
enum Loaded {
    Liked(Vec<Track>),
    Playlists(Vec<PlaylistCard>),
    Albums(Vec<AlbumCard>),
    Artists(Vec<ArtistCard>),
    History(Vec<Track>),
}

impl Model {
    /// Opens the library on `tab`, starting the loads it still needs.
    pub fn open_library(&mut self, tab: LibTab, cx: &mut Context<Self>) {
        self.library.tab = tab;
        if self.view.kind() != ViewKind::Library {
            self.push_view(crate::model::View::Library, cx);
        }
        self.library_show_tab();
        self.library_load_shown(cx);
        cx.notify();
    }

    pub fn library_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.library.tab = LibTab::from_index(index);
        self.library_show_tab();
        self.library_load_shown(cx);
        cx.notify();
    }

    /// Puts the open tab back on one the shown source has.
    fn library_show_tab(&mut self) {
        if let Some(info) = self.library_info() {
            self.library.tab = tab_for(self.library.tab, &info.capabilities);
        }
    }

    /// The sources that keep a library, in the order of the hub.
    pub fn library_sources(&self) -> Vec<ProviderInfo> {
        self.hub
            .infos()
            .into_iter()
            .filter(|info| info.capabilities.library)
            .collect()
    }

    /// The id of the source the Biblioteca page shows.
    pub fn library_source_id(&self) -> Option<String> {
        let available: Vec<String> = self.library_sources().into_iter().map(|info| info.id).collect();
        pick_source(&available, self.library.chosen.as_deref()).map(str::to_string)
    }

    /// The source the Biblioteca page shows.
    pub fn library_info(&self) -> Option<ProviderInfo> {
        let id = self.library_source_id()?;
        self.hub.by_id(&id).map(|provider| provider.info())
    }

    /// Whether some source has a library to show (the account's, a server's or a folder's).
    pub fn library_available(&self) -> bool {
        self.hub.infos().iter().any(|info| info.capabilities.library)
    }

    /// What the first tab is called in the source on screen.
    pub fn liked_label(&self) -> &'static str {
        self.library_info()
            .map_or(LibTab::Liked.label(), |info| liked_label_for(&info))
    }

    /// The chip of a source was pressed: the page shows its library from now on, and the choice
    /// is kept for the next run.
    pub fn library_choose_source(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.library_source_id().as_deref() == Some(id) && self.library.chosen.as_deref() == Some(id) {
            return;
        }
        self.library.chosen = Some(id.to_string());
        let mut browse = settings::browse();
        browse.library_source = Some(id.to_string());
        settings::save_browse(&browse);
        self.library_show_tab();
        self.library_load_shown(cx);
        cx.notify();
    }

    /// The source that owns a song, when it is still in the hub.
    fn owner_info(&self, track_id: &str) -> Option<ProviderInfo> {
        let owner = ids::provider_of(track_id)?;
        self.hub.by_id(owner).map(|provider| provider.info())
    }

    /// Whether the owner of `track_id` lets the user like the song and save it in a list. What
    /// matters is the source the song belongs to, not the one the Biblioteca shows.
    pub fn write_support(&self, track_id: &str) -> Support {
        let Some(info) = self.owner_info(track_id) else {
            return Support::No;
        };
        if info.capabilities.write {
            Support::Yes
        } else if providers::has_account(&info) {
            Support::NeedsLogin
        } else {
            Support::No
        }
    }

    /// The playlists of the source that owns `track_id`: where it can be saved.
    pub fn playlists_of(&self, track_id: &str) -> Load<Arc<Vec<PlaylistCard>>> {
        ids::provider_of(track_id)
            .and_then(|owner| self.library.lists(owner))
            .map_or(Load::Idle, |lists| lists.playlists.clone())
    }

    /// Whether `owner` is the source that carries the account: only its errors mean that the
    /// session is gone. A server that refuses its credentials says so by itself.
    fn is_account_source(&self, owner: &str) -> bool {
        self.hub
            .by_id(owner)
            .is_some_and(|provider| providers::has_account(&provider.info()))
    }

    /// The sources changed (one was added, moved, turned off or removed): what no longer has a
    /// library is forgotten and what the page and the hearts need is brought back.
    pub fn library_sources_changed(&mut self, cx: &mut Context<Self>) {
        let present: Vec<String> = self.library_sources().into_iter().map(|info| info.id).collect();
        self.library.lists.retain(|id, _| present.contains(id));
        self.library.latest.retain(|(id, _), _| present.contains(id));
        self.library_show_tab();
        self.library_ensure(cx);
        cx.notify();
    }

    /// The content of one source changed (a scan finished): its lists load again.
    pub fn library_source_changed(&mut self, id: &str, cx: &mut Context<Self>) {
        self.library.forget(id);
        self.library_ensure(cx);
        cx.notify();
    }

    /// Loads what is on screen and what the hearts need: the liked songs of every source that
    /// lets the user like them, and the open tab of the shown source.
    fn library_ensure(&mut self, cx: &mut Context<Self>) {
        for info in self.library_sources() {
            if info.capabilities.write {
                self.library_load(&info.id, LibTab::Liked, cx);
            }
        }
        if self.view.kind() == ViewKind::Library {
            self.library_load_shown(cx);
        }
    }

    /// Starts the load of the open tab of the shown source when it has never run.
    fn library_load_shown(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.library_source_id() {
            self.library_load(&id, self.library.tab, cx);
        }
    }

    /// Starts the load of `tab` of `source` when it has never run.
    fn library_load(&mut self, source: &str, tab: LibTab, cx: &mut Context<Self>) {
        if self.library.is_idle(source, tab) {
            self.library_request(source, tab, cx);
        }
    }

    /// Loads every list of the sources that carry the account, once, so the tabs and the hearts
    /// are ready before they are opened.
    pub fn library_load_all(&mut self, cx: &mut Context<Self>) {
        for info in self.library_sources() {
            if providers::has_account(&info) {
                for tab in LibTab::ALL {
                    self.library_load(&info.id, tab, cx);
                }
            }
        }
    }

    /// Re-runs the load of one tab of the shown source (the retry button).
    pub fn library_retry(&mut self, tab: LibTab, cx: &mut Context<Self>) {
        if let Some(id) = self.library_source_id() {
            self.library_request(&id, tab, cx);
        }
    }

    /// Re-runs the load of one tab of one source.
    pub fn library_retry_in(&mut self, source: &str, tab: LibTab, cx: &mut Context<Self>) {
        self.library_request(source, tab, cx);
    }

    fn library_request(&mut self, source: &str, tab: LibTab, cx: &mut Context<Self>) {
        let slot = tab as usize;
        self.library.counter += 1;
        let generation = self.library.counter;
        self.library.latest.insert((source.to_string(), slot), generation);
        self.library.lists.entry(source.to_string()).or_default().loading(tab);
        cx.notify();
        let hub = self.hub.clone();
        let hub_used = hub.clone();
        let is_account = self.is_account_source(source);
        let source = source.to_string();
        let label = tab.label();
        cx.spawn(async move |this, cx| {
            let provider = source.clone();
            // One list per task; the others are already on their way by now.
            let result = cx
                .background_spawn(async move {
                    let result = match tab {
                        LibTab::Liked => hub.liked_songs(&provider).map(Loaded::Liked),
                        LibTab::Playlists => hub.library_playlists(&provider).map(Loaded::Playlists),
                        LibTab::Albums => hub.library_albums(&provider).map(Loaded::Albums),
                        LibTab::Artists => hub.library_artists(&provider).map(Loaded::Artists),
                        LibTab::History => hub.history(&provider).map(Loaded::History),
                    };
                    match &result {
                        Ok(_) => log::info!("library «{label}» of {provider}: loaded"),
                        Err(err) => log::warn!("library «{label}» of {provider} failed: {err}"),
                    }
                    result
                })
                .await;
            this.update(cx, |model, cx| {
                if model.library.latest.get(&(source.clone(), slot)) != Some(&generation) {
                    return;
                }
                let error = {
                    let lists = model.library.lists.entry(source.clone()).or_default();
                    match result {
                        Ok(loaded) => {
                            lists.ready(loaded);
                            None
                        }
                        Err(err) => {
                            // Another source refusing its credentials is not the account's
                            // session expiring.
                            let err = if is_account { err } else { providers::foreign_error(err) };
                            lists.failed(tab, LoadError::from(err.clone()));
                            Some(err)
                        }
                    }
                };
                if let Some(error) = error.filter(|_| is_account) {
                    model.session_error(&hub_used, &error, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Forgets the lists of the sources that carry the account: after a logout, or when the
    /// session expired. The servers and folders keep theirs.
    pub fn library_clear(&mut self) {
        let accounts: Vec<String> = self
            .hub
            .infos()
            .into_iter()
            .filter(providers::has_account)
            .map(|info| info.id)
            .collect();
        for id in accounts {
            self.library.forget(&id);
        }
    }

    /// The first error among the lists of every source, if any failed.
    pub fn library_error(&self) -> Option<&LoadError> {
        self.library.lists.values().find_map(SourceLists::first_error)
    }

    /// Whether the list behind the open tab finished loading (or gave up).
    pub fn library_settled(&self) -> bool {
        self.library_source_id()
            .and_then(|id| self.library.lists(&id))
            .is_some_and(|lists| lists.state(self.library.tab).is_settled())
    }

    /// Whether `track_id` is in the liked songs of the source that owns it, according to the
    /// list already loaded.
    pub fn is_liked(&self, track_id: &str) -> bool {
        ids::provider_of(track_id)
            .and_then(|owner| self.library.lists(owner))
            .and_then(|lists| lists.liked.ready())
            .is_some_and(|list| list.iter().any(|track| track.id == track_id))
    }

    /// Marks the current song as liked (or not), the way the heart does.
    pub fn toggle_like(&mut self, track: Track, cx: &mut Context<Self>) {
        match self.write_support(&track.id) {
            Support::Yes => {}
            Support::NeedsLogin => {
                self.say("Inicia sesión para dar «Me gusta»", cx);
                return;
            }
            Support::No => {
                self.say("Esta fuente no tiene «Me gusta»", cx);
                return;
            }
        }
        let was_liked = self.is_liked(&track.id);
        let liked = !was_liked;
        // The liked list is still on its way (or never asked for, after a fresh login or a new
        // source): start the load and say so instead of a heart that changes nothing.
        if !self.library.liked_ready(&track.id) {
            if let Some(owner) = ids::provider_of(&track.id) {
                self.library_load(owner, LibTab::Liked, cx);
            }
            self.say("Tus Me gusta aún se están cargando…", cx);
            cx.notify();
            return;
        }
        self.apply_like(&track, liked);
        cx.notify();
        let hub = self.hub.clone();
        let hub_used = hub.clone();
        let id = track.id.clone();
        let label = track.title.clone();
        let is_account = ids::provider_of(&id).is_some_and(|owner| self.is_account_source(owner));
        cx.spawn(async move |this, cx| {
            let request_id = id.clone();
            let result = cx
                .background_spawn(async move { hub.set_liked(&request_id, liked) })
                .await;
            this.update(cx, |model, cx| {
                match result {
                    Ok(()) => log::info!("like {id} -> {liked}"),
                    Err(err) => {
                        log::warn!("like {id} failed: {err}");
                        // Optimistic: put it back the way it was.
                        model.apply_like(&track, was_liked);
                        if !(is_account && model.session_error(&hub_used, &err, cx)) {
                            model.say(
                                if liked {
                                    format!("No se pudo dar «Me gusta» a «{label}»")
                                } else {
                                    format!("No se pudo quitar «Me gusta» a «{label}»")
                                },
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The cache half of [`Model::toggle_like`]: no network, no waiting. It changes the liked
    /// songs of the source that owns the song.
    fn apply_like(&mut self, track: &Track, liked: bool) {
        // The recommendations of the home page come from what is liked.
        self.home_stale = true;
        let Some(owner) = ids::provider_of(&track.id) else {
            return;
        };
        let Some(lists) = self.library.lists.get_mut(owner) else {
            return;
        };
        let Some(list) = lists.liked.ready().map(|list| (**list).clone()) else {
            return;
        };
        let mut list = list;
        let present = list.iter().position(|t| t.id == track.id);
        match (liked, present) {
            (true, None) => list.insert(0, track.clone()),
            (false, Some(index)) => {
                list.remove(index);
            }
            _ => return,
        }
        lists.liked = Load::Ready(Arc::new(list));
    }

    /// The heart of the current song, wherever it is drawn.
    pub fn toggle_like_current(&mut self, cx: &mut Context<Self>) {
        match self.current.clone() {
            Some(track) => self.toggle_like(track, cx),
            None => self.say("Todavía no hay nada sonando", cx),
        }
    }

    /// Adds `track` at the end of one of the playlists of its source.
    pub fn add_to_playlist(&mut self, playlist_id: String, track: Track, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        let hub_used = hub.clone();
        let id = track.id.clone();
        let title = track.title.clone();
        let is_account = ids::provider_of(&id).is_some_and(|owner| self.is_account_source(owner));
        self.say("Agregando a la lista…", cx);
        cx.spawn(async move |this, cx| {
            let target = playlist_id.clone();
            let result = cx
                .background_spawn(async move { hub.add_to_playlist(&playlist_id, &id) })
                .await;
            this.update(cx, |model, cx| {
                match result {
                    Ok(()) => {
                        model.dialogs.close(cx);
                        model.say(format!("«{title}» quedó en la lista"), cx);
                        model.reload_playlist_if_open(&target, cx);
                    }
                    Err(err) => {
                        log::warn!("add to playlist failed: {err}");
                        // An expired session already says so; the generic note would bury it.
                        if !(is_account && model.session_error(&hub_used, &err, cx)) {
                            model.say("No se pudo agregar a la lista", cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reloads the playlist page when it is the one that just received a song, so the new row
    /// shows without leaving and coming back.
    fn reload_playlist_if_open(&mut self, playlist_id: &str, cx: &mut Context<Self>) {
        let open = match &self.view {
            crate::model::View::Playlist { id, .. } => crate::model::same_playlist(id, playlist_id),
            _ => false,
        };
        if open {
            self.retry_view(cx);
        }
    }

    /// Creates a playlist with `track` in it, in the source that owns the song, then reloads the
    /// lists of that source.
    pub fn create_playlist_with(&mut self, title: String, track: Track, cx: &mut Context<Self>) {
        let title = title.trim().to_string();
        if title.is_empty() {
            self.say("La lista necesita un nombre", cx);
            return;
        }
        let hub = self.hub.clone();
        let hub_used = hub.clone();
        let id = track.id.clone();
        let label = title.clone();
        let owner = ids::provider_of(&id).map(str::to_string);
        let is_account = owner.as_deref().is_some_and(|owner| self.is_account_source(owner));
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { hub.create_playlist(&title, &id) })
                .await;
            this.update(cx, |model, cx| {
                match result {
                    Ok(_playlist_id) => {
                        model.dialogs.close(cx);
                        if let Some(owner) = &owner {
                            model.library_request(owner, LibTab::Playlists, cx);
                        }
                        model.say(format!("Lista «{label}» creada"), cx);
                    }
                    Err(err) => {
                        log::warn!("create playlist failed: {err}");
                        if !(is_account && model.session_error(&hub_used, &err, cx)) {
                            model.say("No se pudo crear la lista", cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

// ---------------------------------------------------------------- the page

/// The body of the Biblioteca page. The rows and the cards come from [`Page`]: this only picks
/// which ones to show and what to do when a tab has nothing.
pub fn body(
    model: &Entity<Model>,
    page: &mut Page,
    s: &Scheme,
    window: &mut gpui::Window,
    cx: &mut Context<Page>,
) -> AnyElement {
    let (tab, dark, source, sources, liked_label, lists) = {
        let model = model.read(cx);
        let source = model.library_info();
        let lists = source
            .as_ref()
            .and_then(|info| model.library.lists(&info.id))
            .cloned()
            .unwrap_or_default();
        (
            model.library.tab,
            model.dark,
            source,
            model.library_sources(),
            model.liked_label(),
            lists,
        )
    };
    let titles = counts(&lists);
    let s = *s;

    let Some(source) = source else {
        return div()
            .flex()
            .flex_col()
            .px(px(20.))
            .pb(px(40.))
            .child(heading(&s, "Biblioteca", "Solo con una cuenta"))
            .child(hint(
                &s,
                "Inicia sesión para tener tus Me gusta, tus listas, tus álbumes y tu historial.",
            ))
            .into_any_element();
    };
    // A folder or a server has no account: its pages say where the music is, and the tabs it
    // cannot fill (the history) are not offered.
    let account_library = providers::has_account(&source);
    let local_library = providers::is_local(&source);
    let tab = tab_for(tab, &source.capabilities);

    let tabs: Vec<Segment> = LibTab::ALL
        .into_iter()
        .zip(titles)
        .filter(|(tab, _)| *tab != LibTab::History || source.capabilities.history)
        .map(|(tab, count)| {
            let label = if tab == LibTab::Liked { liked_label } else { tab.label() };
            Segment::label(if count.is_empty() {
                label.to_string()
            } else {
                format!("{label} · {count}")
            })
        })
        .collect();
    let entity = model.clone();
    let switch = SegmentedButtons::new(
        "library-tabs",
        tabs,
        tab as usize,
    )
    .on_change(move |index, _, cx| {
        entity.update(cx, |model, cx| model.library_tab(index, cx));
    });

    let mut column = div()
        .flex()
        .flex_col()
        .px(px(20.))
        .pb(px(44.))
        .child(heading(
            &s,
            "Biblioteca",
            &if account_library {
                "Lo que guardó tu cuenta".to_string()
            } else {
                format!("Lo que hay en {}", source.name)
            },
        ))
        .children(source_chips(model, &sources, &source.id))
        .child(switch)
        .child(div().h(px(18.)));

    let retry = {
        let entity = model.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut gpui::App| {
            entity.update(cx, |model, cx| model.library_retry(tab, cx));
        }
    };

    match tab {
        LibTab::Liked => {
            let state = lists.liked.clone();
            column = column.child(match state {
                Load::Idle | Load::Loading => loading_block(
                    &s,
                    if local_library { "Cargando tus canciones…" } else { "Cargando tus Me gusta…" },
                ),
                Load::Failed(err) => {
                    let retry = retry.clone();
                    let title = if local_library {
                        "No se pudieron cargar tus canciones"
                    } else {
                        "No se pudieron cargar tus Me gusta"
                    };
                    error_block(&s, &err, title, retry)
                }
                Load::Ready(list) if list.is_empty() => hint(
                    &s,
                    if local_library {
                        "Todavía no hay canciones. Agrega una carpeta en «Fuentes de música» y actualiza la biblioteca."
                    } else {
                        "Todavía no le diste «Me gusta» a nada. El corazón de cada canción lo guarda aquí."
                    },
                ),
                Load::Ready(list) => page.song_list(&s, &list, true, dark, window, cx),
            });
        }
        LibTab::Playlists => {
            let state = lists.playlists.clone();
            column = column.child(match state {
                Load::Idle | Load::Loading => loading_block(&s, "Cargando tus listas…"),
                Load::Failed(err) => {
                    let retry = retry.clone();
                    error_block(&s, &err, "No se pudieron cargar tus listas", retry)
                }
                Load::Ready(list) if list.is_empty() => hint(
                    &s,
                    if source.capabilities.write {
                        "No tienes listas todavía. Puedes crear una desde el menú de cualquier canción."
                    } else {
                        "No hay listas en esta fuente."
                    },
                ),
                Load::Ready(list) => page.playlist_grid(&s, &list, dark, window, cx),
            });
        }
        LibTab::Albums => {
            let state = lists.albums.clone();
            column = column.child(match state {
                Load::Idle | Load::Loading => loading_block(&s, "Cargando tus álbumes…"),
                Load::Failed(err) => {
                    let retry = retry.clone();
                    error_block(&s, &err, "No se pudieron cargar tus álbumes", retry)
                }
                Load::Ready(list) if list.is_empty() => hint(
                    &s,
                    if account_library {
                        "Todavía no guardaste ningún álbum."
                    } else {
                        "No hay álbumes en esta fuente todavía."
                    },
                ),
                Load::Ready(list) => page.album_grid(&s, &list, dark, window, cx),
            });
        }
        LibTab::Artists => {
            let state = lists.artists.clone();
            column = column.child(match state {
                Load::Idle | Load::Loading => loading_block(&s, "Cargando tus artistas…"),
                Load::Failed(err) => {
                    let retry = retry.clone();
                    error_block(&s, &err, "No se pudieron cargar tus artistas", retry)
                }
                Load::Ready(list) if list.is_empty() => hint(
                    &s,
                    if account_library {
                        "Todavía no sigues a ningún artista."
                    } else {
                        "No hay artistas en esta fuente todavía."
                    },
                ),
                Load::Ready(list) => page.artist_grid(&s, &list, dark, window, cx),
            });
        }
        LibTab::History => {
            let state = lists.history.clone();
            column = column.child(match state {
                Load::Idle | Load::Loading => loading_block(&s, "Cargando tu historial…"),
                Load::Failed(err) => {
                    let retry = retry.clone();
                    error_block(&s, &err, "No se pudo cargar tu historial", retry)
                }
                Load::Ready(list) if list.is_empty() => {
                    hint(&s, "Todavía no hay nada en tu historial.")
                }
                Load::Ready(list) => page.song_list(&s, &list, true, dark, window, cx),
            });
        }
    }
    column.into_any_element()
}

/// How many items each tab holds, as text for the segmented buttons; empty while loading.
fn counts(lists: &SourceLists) -> [String; 5] {
    let liked = lists.liked.ready().map(|list| list.len());
    let playlists = lists.playlists.ready().map(|list| list.len());
    let albums = lists.albums.ready().map(|list| list.len());
    let artists = lists.artists.ready().map(|list| list.len());
    let history = lists.history.ready().map(|list| list.len());
    [liked, playlists, albums, artists, history]
        .map(|count| count.map_or_else(String::new, |count| count.to_string()))
}

/// One chip per source that keeps a library, over the tabs: it picks whose library the page
/// shows. With a single source there is nothing to choose, and nothing is drawn.
fn source_chips(model: &Entity<Model>, sources: &[ProviderInfo], shown: &str) -> Option<AnyElement> {
    if sources.len() < 2 {
        return None;
    }
    let chips = sources.iter().enumerate().map(|(index, info)| {
        let entity = model.clone();
        let id = info.id.clone();
        Chip::new(("library-source", index), info.name.clone())
            .filter(info.id == shown)
            .max_w(px(220.))
            .on_click(move |_, _, cx| {
                entity.update(cx, |model, cx| model.library_choose_source(&id, cx));
            })
    });
    Some(
        div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .pb(px(14.))
            .children(chips)
            .into_any_element(),
    )
}

fn hint(s: &Scheme, text: &str) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.))
        .py(px(64.))
        .w_full()
        .child(
            div()
                .type_emphasized(HEADLINE_SMALL)
                .text_color(s.on_surface)
                .child("Nada por aquí todavía"),
        )
        .child(
            div()
                .max_w(px(460.))
                .type_style(BODY_MEDIUM)
                .text_color(alpha(s.on_surface_variant, 0.9))
                .text_center()
                .child(text.to_string()),
        )
        .into_any_element()
}

/// The "Me gusta" heart, in the place each view needs it.
pub fn heart(
    model: &Entity<Model>,
    track: Option<&Track>,
    id: impl Into<SharedString>,
    size: f32,
    cx: &mut gpui::App,
) -> AnyElement {
    let (support, liked) = {
        let model = model.read(cx);
        (
            track.map(|track| model.write_support(&track.id)),
            track.is_some_and(|track| model.is_liked(&track.id)),
        )
    };
    // A source with no likes (a folder) has no heart: leave its place empty so nothing moves.
    if support == Some(Support::No) {
        return div().size(px(size)).into_any_element();
    }
    let signed_in = support != Some(Support::NeedsLogin);
    let has_song = track.is_some();
    let track = track.cloned();
    let entity = model.clone();
    gpui_m3::IconButton::new(id.into(), icon(if liked { "heart-filled" } else { "heart" }))
        .size(px(size))
        .tooltip(if !has_song {
            "Elige una canción"
        } else if !signed_in {
            "Inicia sesión para dar Me gusta"
        } else if liked {
            "Quitar de Me gusta"
        } else {
            "Me gusta"
        })
        .when(liked, |button| button.filled())
        .when(!has_song || !signed_in, |button| button.disabled(true))
        .on_click(move |_, _, cx| {
            // Inside a song row the click is the heart's alone: it never starts the song.
            cx.stop_propagation();
            if let Some(track) = track.clone() {
                entity.update(cx, |model, cx| model.toggle_like(track, cx));
            }
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn the_library_shows_the_chosen_source_or_the_first_one() {
        let sources = ids(&["ytm", "casa", "disco"]);
        // Nothing chosen: the first one, in the order of the hub.
        assert_eq!(pick_source(&sources, None), Some("ytm"));
        assert_eq!(pick_source(&sources, Some("casa")), Some("casa"));
        // A choice that is gone (the source was removed or turned off) falls back to the first.
        assert_eq!(pick_source(&sources, Some("otra")), Some("ytm"));
        assert_eq!(pick_source(&ids(&["casa"]), Some("ytm")), Some("casa"));
        assert_eq!(pick_source(&[], Some("ytm")), None);
        assert_eq!(pick_source(&[], None), None);
    }

    #[test]
    fn the_tab_follows_what_the_source_keeps() {
        let with_history = Capabilities { history: true, ..Capabilities::default() };
        let without = Capabilities::default();
        assert_eq!(tab_for(LibTab::History, &with_history), LibTab::History);
        assert_eq!(tab_for(LibTab::History, &without), LibTab::Liked);
        assert_eq!(tab_for(LibTab::Albums, &without), LibTab::Albums);
    }

    fn info(kind: &str) -> ProviderInfo {
        ProviderInfo {
            id: "x".into(),
            kind: kind.into(),
            name: "X".into(),
            capabilities: Capabilities::default(),
        }
    }

    #[test]
    fn each_kind_of_source_names_its_first_tab() {
        assert_eq!(liked_label_for(&info("ytmusic")), "Me gusta");
        assert_eq!(liked_label_for(&info("subsonic")), "Favoritos");
        assert_eq!(liked_label_for(&info("local")), "Canciones");
    }

    #[test]
    fn forgetting_a_source_keeps_the_others_and_never_reuses_a_request_number() {
        let mut library = Library::new(Some("casa".into()));
        for id in ["ytm", "casa"] {
            library.lists.entry(id.to_string()).or_default().liked = Load::Loading;
            library.latest.insert((id.to_string(), 0), 7);
        }
        library.counter = 7;
        assert!(!library.is_idle("ytm", LibTab::Liked));
        assert!(library.is_idle("ytm", LibTab::Albums));
        library.forget("ytm");
        assert!(library.is_idle("ytm", LibTab::Liked));
        assert!(!library.latest.contains_key(&("ytm".to_string(), 0)));
        // An answer to the old request finds nothing waiting for it.
        assert_eq!(library.latest.get(&("ytm".to_string(), 0)), None);
        assert!(!library.is_idle("casa", LibTab::Liked));
        assert_eq!(library.counter, 7);
    }

    #[test]
    fn the_heart_waits_until_the_liked_list_is_loaded() {
        let mut library = Library::new(None);
        // Nothing loaded yet (fresh login, new source): the heart must not change anything.
        assert!(!library.liked_ready("ytm:a"));
        library.lists.entry("ytm".to_string()).or_default().liked = Load::Loading;
        assert!(!library.liked_ready("ytm:a"));
        // Another source loading does not count for this song's owner.
        library.lists.entry("casa".to_string()).or_default().liked =
            Load::Ready(Arc::new(Vec::new()));
        assert!(!library.liked_ready("ytm:a"));
        assert!(library.liked_ready("casa:s1"));
        // Once loaded, the heart may change it.
        library.lists.entry("ytm".to_string()).or_default().liked =
            Load::Ready(Arc::new(Vec::new()));
        assert!(library.liked_ready("ytm:a"));
    }

    #[test]
    fn the_first_error_of_a_source_is_found_among_its_lists() {
        let mut lists = SourceLists::default();
        assert!(lists.first_error().is_none());
        lists.failed(LibTab::Albums, LoadError::from(play_provider::ProviderError::SignedOut));
        assert!(lists.first_error().is_some_and(LoadError::is_signed_out));
        lists.ready(Loaded::Albums(Vec::new()));
        assert!(lists.first_error().is_none());
    }
}
