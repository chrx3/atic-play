//! "Fuentes de música": the sheet where the user adds, orders and removes the places the music
//! comes from (a Navidrome / Subsonic server, folders of files), and what the model does behind it.
//!
//! The data and the rules are in [`crate::sources`]; the providers are built in
//! [`crate::providers`]. Here are the state of the sheet, the actions (all of them keep the
//! network, the keyring and the scan on background threads) and the sheet itself.
//!
//! A secret is typed in a field, travels to the keyring from a background thread and is cleared
//! from the field right away. It is never logged, never kept in the model and never written to
//! `settings.json`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use gpui::{
    AnyElement, AnyView, App, AppContext as _, ClickEvent, Context, Entity, InteractiveElement,
    IntoElement, ParentElement, PathPromptOptions, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_m3::{
    Button, Dialog, Icon, IconButton, LinearProgress, LoadingIndicator, Scheme, Segment,
    SegmentedButtons, Switch, TextField, TextFieldEvent, Theme,
    theme::type_scale::{BODY_MEDIUM, BODY_SMALL, LABEL_MEDIUM, TITLE_MEDIUM, TypeScaleExt},
};
use play_local::{LibraryWatcher, LocalLibrary, ScanPhase, ScanReport, WatchEvent};
use play_provider::{Prefs, ProviderError, Quality};
use play_subsonic::{ServerInfo, SubsonicProvider};

use crate::icons::icon;
use crate::model::Model;
use crate::providers::{self, Built, YTM_ID};
use crate::settings;
use crate::sources::{
    self, AuthKind, FormErrors, GainChoice, KIND_LOCAL, KIND_SUBSONIC, LocalSettings, SourceConfig,
    SourceRow, SourceSettings, SourceStatus, SubsonicForm,
};

/// How often the sheet reads the progress of a scan.
const SCAN_POLL: Duration = Duration::from_millis(250);

/// How often the app picks up what the folder watchers saw.
const WATCH_POLL: Duration = Duration::from_millis(500);

/// The name the first folder gives to the local library.
const LOCAL_NAME: &str = "Biblioteca local";

// ---------------------------------------------------------------- state

/// Which page of the sheet is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    List,
    Form,
}

/// What the "Probar conexión" button found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TestState {
    Idle,
    Testing,
    Passed(String),
    Failed(String),
}

/// A scan that is running: what it has read so far and how to stop it.
pub struct ScanState {
    pub done: usize,
    /// Files to read; 0 while the folders are still being listed.
    pub total: usize,
    cancel: Arc<AtomicBool>,
    generation: u64,
}

/// The counters the scan thread updates and the sheet reads.
#[derive(Default)]
struct ScanCounters {
    done: AtomicUsize,
    total: AtomicUsize,
}

/// The "Agregar servidor" form.
pub struct FormState {
    /// The id of the server being edited; `None` when it is a new one.
    pub editing: Option<String>,
    /// Whether the server being edited already has a secret saved: an empty field keeps it.
    pub has_secret: bool,
    pub auth: AuthKind,
    pub allow_invalid_certs: bool,
    pub replay_gain: GainChoice,
    pub errors: FormErrors,
    pub test: TestState,
    pub saving: bool,
    test_generation: u64,
    name: Entity<TextField>,
    url: Entity<TextField>,
    username: Entity<TextField>,
    password: Entity<TextField>,
    api_key: Entity<TextField>,
}

pub struct SourcesState {
    pub open: bool,
    pub screen: Screen,
    /// What is kept in `settings.json` about the sources the user added.
    pub configs: Vec<SourceConfig>,
    /// The providers made from them, with the handles to change them while they run.
    built: HashMap<String, Built>,
    /// What each provider said the last time it was asked (on a background thread).
    pub status: HashMap<String, SourceStatus>,
    pub scans: HashMap<String, ScanState>,
    /// What each finished scan found, as a sentence.
    pub reports: HashMap<String, String>,
    /// The folder watcher of each local source, while it runs. Dropping one stops its thread:
    /// a source never has two, and removing or turning off the source drops its watcher.
    watchers: HashMap<String, LibraryWatcher>,
    /// The sources are still being built after the app opened.
    pub loading: bool,
    /// The source waiting for a second click on "Quitar".
    pub removing: Option<String>,
    /// Which ReplayGain value is used when normalization is on.
    pub replay_gain: GainChoice,
    pub form: FormState,
    status_generation: u64,
    scan_generation: u64,
}

impl SourcesState {
    pub fn new(cx: &mut Context<Model>) -> Self {
        let field = |cx: &mut Context<Model>, label: &'static str, hint: &'static str| {
            cx.new(|cx| TextField::new(cx).label(label).placeholder(hint))
        };
        // The password and the API key are drawn as dots and cannot be copied out of the field.
        let secret = |cx: &mut Context<Model>, label: &'static str, hint: &'static str| {
            cx.new(|cx| TextField::new(cx).label(label).placeholder(hint).secret(true))
        };
        let form = FormState {
            editing: None,
            has_secret: false,
            auth: AuthKind::Password,
            allow_invalid_certs: false,
            replay_gain: GainChoice::Track,
            errors: FormErrors::default(),
            test: TestState::Idle,
            saving: false,
            test_generation: 0,
            name: field(cx, "Nombre", "Mi Navidrome"),
            url: field(cx, "Dirección del servidor", "https://demo.navidrome.org"),
            username: field(cx, "Usuario", "Tu usuario"),
            password: secret(cx, "Contraseña", "Tu contraseña"),
            api_key: secret(cx, "Clave de API", "Tu clave de API"),
        };
        Self {
            open: false,
            screen: Screen::List,
            configs: settings::sources(),
            built: HashMap::new(),
            status: HashMap::new(),
            scans: HashMap::new(),
            reports: HashMap::new(),
            watchers: HashMap::new(),
            loading: false,
            removing: None,
            replay_gain: settings::replay_gain(),
            form,
            status_generation: 0,
            scan_generation: 0,
        }
    }

    fn local_library(&self, id: &str) -> Option<Arc<LocalLibrary>> {
        self.built.get(id).and_then(|built| built.local.clone())
    }

    fn config(&self, id: &str) -> Option<&SourceConfig> {
        self.configs.iter().find(|config| config.id == id)
    }

    /// The first local library the user has, if any.
    fn first_local(&self) -> Option<&SourceConfig> {
        self.configs.iter().find(|config| config.kind() == KIND_LOCAL)
    }

    fn ids(&self) -> Vec<String> {
        let mut ids = vec![YTM_ID.to_string()];
        ids.extend(self.configs.iter().map(|config| config.id.clone()));
        ids
    }

    /// The secret fields start over each time: they never keep what was typed.
    fn secret_fields(&self) -> [&Entity<TextField>; 2] {
        [&self.form.password, &self.form.api_key]
    }
}

// ---------------------------------------------------------------- words

/// What a finished scan found, as a sentence for the sheet.
pub fn scan_summary(report: &ScanReport, songs: usize) -> String {
    let mut text = if report.cancelled {
        format!("Escaneo cancelado · {}", songs_text(songs))
    } else if report.added + report.updated + report.removed == 0 {
        format!("Sin cambios · {}", songs_text(songs))
    } else {
        let mut changes = Vec::new();
        if report.added > 0 {
            changes.push(format!("{} nuevas", report.added));
        }
        if report.updated > 0 {
            changes.push(format!("{} actualizadas", report.updated));
        }
        if report.removed > 0 {
            changes.push(format!("{} quitadas", report.removed));
        }
        format!("{} · {}", songs_text(songs), changes.join(", "))
    };
    if !report.failed.is_empty() {
        text.push_str(&format!(" · {} no se pudieron leer", plural(report.failed.len(), "archivo")));
    }
    if !report.unreadable_roots.is_empty() {
        text.push_str(" · Una carpeta no está disponible");
    }
    text
}

fn songs_text(songs: usize) -> String {
    plural(songs, "canción")
}

/// "1 canción", "3 canciones"; the plural of "archivo" is "archivos".
fn plural(count: usize, noun: &str) -> String {
    match (count, noun) {
        (1, noun) => format!("1 {noun}"),
        (count, "canción") => format!("{count} canciones"),
        (count, noun) => format!("{count} {noun}s"),
    }
}

/// What the server said about itself, for the green line under the form.
pub fn server_text(info: &ServerInfo) -> String {
    let mut name = info.server_type.clone().unwrap_or_default();
    if let Some(first) = name.get(..1) {
        name = first.to_uppercase() + &name[1..];
    }
    let mut text = match (name.trim().is_empty(), &info.server_version) {
        (true, _) => "Conectado al servidor".to_string(),
        (false, Some(version)) => format!("Conectado a {name} {version}"),
        (false, None) => format!("Conectado a {name}"),
    };
    if info.open_subsonic {
        text.push_str(" (OpenSubsonic)");
    }
    text
}

/// Whether a source may be watched for changes on the disk: a local folder source, enabled and
/// built, with no watcher running yet. Pure so the rule can be tested.
fn may_watch(kind: Option<&str>, enabled: bool, built: bool, watching: bool) -> bool {
    kind == Some(KIND_LOCAL) && enabled && built && !watching
}

/// Why the test failed, in words that say what to change.
pub fn test_error_text(error: &ProviderError, auth: AuthKind, allow_invalid_certs: bool) -> String {
    match error {
        ProviderError::SignedOut => match auth {
            AuthKind::Password => "El usuario o la contraseña no son correctos.".to_string(),
            AuthKind::ApiKey => "La clave de API no es correcta.".to_string(),
        },
        ProviderError::Network(_) if !allow_invalid_certs => format!(
            "{error}. Si el servidor usa un certificado propio, activa «Aceptar certificados no válidos»."
        ),
        other => format!("{other}."),
    }
}

// ---------------------------------------------------------------- the model

impl Model {
    // ------------------------------------------------------------ opening and closing

    pub fn open_sources(&mut self, cx: &mut Context<Self>) {
        self.close_account_sheet(cx);
        self.dialogs.close(cx);
        self.sources.open = true;
        self.sources.screen = Screen::List;
        self.sources.removing = None;
        self.refresh_source_status(cx);
        cx.notify();
    }

    pub fn close_sources(&mut self, cx: &mut Context<Self>) {
        self.sources.open = false;
        self.sources.screen = Screen::List;
        self.sources.removing = None;
        self.clear_form(cx);
        cx.notify();
    }

    // ------------------------------------------------------------ start

    /// Builds the sources the user added, on a background thread (the keyring and the index files
    /// are read there), then puts them in the hub and starts the incremental rescan of the local
    /// libraries. Called once, when the app opens.
    pub fn load_sources(&mut self, cx: &mut Context<Self>) {
        let configs = self.sources.configs.clone();
        if configs.is_empty() {
            return;
        }
        self.sources.loading = true;
        let gain = self.sources.replay_gain;
        cx.spawn(async move |this, cx| {
            let built = cx
                .background_spawn(async move {
                    configs
                        .iter()
                        .map(|config| (config.id.clone(), providers::build_source(config, gain)))
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |model, cx| {
                model.sources.loading = false;
                model.sources.built.extend(built);
                model.rebuild_hub(cx);
                model.refresh_source_status(cx);
                let locals: Vec<String> = model
                    .sources
                    .configs
                    .iter()
                    .filter(|config| config.kind() == KIND_LOCAL && sources::is_enabled(&model.prefs, &config.id))
                    .map(|config| config.id.clone())
                    .collect();
                for id in locals {
                    model.rescan_local(&id, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Makes the hub again from YouTube Music (or the fake catalog) and the sources that are on,
    /// in the order of preference. When that changes which provider the pages come from, they
    /// load again.
    fn rebuild_hub(&mut self, cx: &mut Context<Self>) {
        let catalog_before = providers::catalog_provider(&self.hub).ok();
        let mut list: Vec<Arc<dyn play_provider::Provider>> = self
            .hub
            .providers()
            .iter()
            .filter(|provider| providers::has_account(&provider.info()))
            .cloned()
            .collect();
        for config in &self.sources.configs {
            if !sources::is_enabled(&self.prefs, &config.id) {
                continue;
            }
            if let Some(built) = self.sources.built.get(&config.id) {
                list.push(built.provider.clone());
            }
        }
        self.hub = Arc::new(providers::hub_in_order(list, &self.prefs));
        let names: Vec<String> = self.hub.infos().into_iter().map(|info| info.id).collect();
        log::info!("music sources: {}", names.join(", "));
        // Sources that left or were turned off stop being watched; the ones that stay keep the
        // watcher they have (at most one per source, started after their rescan).
        let stale: Vec<String> = self
            .sources
            .watchers
            .keys()
            .filter(|id| {
                let kind = self.sources.config(id).map(|config| config.kind());
                !may_watch(
                    kind,
                    sources::is_enabled(&self.prefs, id),
                    self.sources.local_library(id).is_some(),
                    false,
                )
            })
            .cloned()
            .collect();
        for id in stale {
            self.sources.watchers.remove(&id);
        }
        if catalog_before != providers::catalog_provider(&self.hub).ok() {
            self.refresh_home(cx);
        }
        // Each source keeps its own library: the ones that left are forgotten, the new ones load.
        self.library_sources_changed(cx);
        cx.notify();
    }

    /// The content of a source changed (a scan finished): the pages that show it load again.
    fn source_content_changed(&mut self, id: &str, cx: &mut Context<Self>) {
        if providers::catalog_provider(&self.hub).ok().as_deref() == Some(id) {
            self.refresh_home(cx);
        }
        self.library_source_changed(id, cx);
    }

    // ------------------------------------------------------------ status

    /// Asks every provider how it is doing. A Subsonic server answers with a `ping`, so this runs
    /// on a background thread and the sheet shows the last answer.
    pub fn refresh_source_status(&mut self, cx: &mut Context<Self>) {
        self.sources.status_generation += 1;
        let generation = self.sources.status_generation;
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let entries = cx.background_spawn(async move { hub.entries() }).await;
            this.update(cx, |model, cx| {
                if model.sources.status_generation != generation {
                    return;
                }
                model.sources.status = entries
                    .into_iter()
                    .map(|entry| (entry.info.id, SourceStatus::from_provider(entry.status)))
                    .collect();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The line under the name of a source.
    fn source_status(&self, row: &SourceRow) -> SourceStatus {
        if let Some(scan) = self.sources.scans.get(&row.id) {
            return SourceStatus::Scanning { done: scan.done, total: scan.total };
        }
        if row.built_in {
            return if self.account.expired { SourceStatus::NeedsLogin } else { SourceStatus::Connected };
        }
        if self.sources.loading && !self.sources.built.contains_key(&row.id) {
            return SourceStatus::Checking;
        }
        self.sources.status.get(&row.id).copied().unwrap_or(SourceStatus::Checking)
    }

    // ------------------------------------------------------------ the list

    pub fn update_prefs(&mut self, change: impl FnOnce(&mut Prefs), cx: &mut Context<Self>) {
        change(&mut self.prefs);
        settings::save_music(&self.prefs);
        cx.notify();
    }

    pub fn set_source_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        let Some(kind) = self.sources.config(id).map(|config| config.kind()) else {
            return;
        };
        self.update_prefs(|prefs| sources::set_enabled(prefs, id, kind, enabled), cx);
        self.rebuild_hub(cx);
        self.refresh_source_status(cx);
        if enabled && kind == KIND_LOCAL {
            self.rescan_local(id, cx);
        } else if !enabled {
            self.sources.watchers.remove(id);
            self.cancel_scan(id);
        }
    }

    pub fn move_source(&mut self, id: &str, up: bool, cx: &mut Context<Self>) {
        let known = self.sources.ids();
        let mut moved = false;
        self.update_prefs(|prefs| moved = sources::move_source(prefs, &known, id, up), cx);
        if moved {
            self.rebuild_hub(cx);
        }
    }

    pub fn set_source_quality(&mut self, id: &str, quality: Quality, cx: &mut Context<Self>) {
        let kind = self.sources.config(id).map_or(providers::YTM_KIND, |config| config.kind());
        self.update_prefs(|prefs| sources::set_max_quality(prefs, id, kind, quality), cx);
    }

    /// First click arms the button, the second removes the source.
    pub fn remove_source(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.sources.removing.as_deref() != Some(id) {
            self.sources.removing = Some(id.to_string());
            cx.notify();
            return;
        }
        self.sources.removing = None;
        let Some(config) = self.sources.config(id).cloned() else {
            return;
        };
        self.cancel_scan(id);
        self.sources.configs.retain(|other| other.id != id);
        self.sources.built.remove(id);
        self.sources.watchers.remove(id);
        self.sources.status.remove(id);
        self.sources.reports.remove(id);
        settings::save_sources(&self.sources.configs);
        self.update_prefs(|prefs| sources::forget(prefs, id), cx);
        self.rebuild_hub(cx);
        let name = config.name.clone();
        let id = id.to_string();
        // The secret and the index are ours to delete: the music files are never touched.
        cx.background_spawn(async move {
            if config.kind() == KIND_SUBSONIC
                && let Err(err) = play_account::delete_provider_secret(&id)
            {
                log::warn!("source {id}: the secret could not be deleted ({err})");
            }
            if config.kind() == KIND_LOCAL {
                let index = settings::local_index_path(&id);
                let _ = std::fs::remove_file(&index);
                let _ = std::fs::remove_dir_all(index.with_file_name(format!("local-{id}-covers")));
            }
        })
        .detach();
        self.say(format!("Quitaste «{name}»"), cx);
    }

    // ------------------------------------------------------------ local folders

    /// Opens the system folder picker and adds what was chosen to the local library.
    pub fn pick_music_folders(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Elige tu carpeta de música".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            this.update(cx, |model, cx| model.add_music_folders(paths, cx)).ok();
        })
        .detach();
    }

    fn add_music_folders(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut folders: Vec<String> = paths.iter().filter_map(|path| path.to_str().map(str::to_string)).collect();
        if folders.len() < paths.len() {
            self.say("Una carpeta tiene un nombre que Atic Play no puede leer", cx);
        }
        if folders.is_empty() {
            return;
        }
        let id = match self.sources.first_local() {
            Some(config) => {
                let SourceSettings::Local(local) = &config.settings else {
                    return;
                };
                let id = config.id.clone();
                let mut all = local.folders.clone();
                folders.retain(|folder| !all.contains(folder));
                if folders.is_empty() {
                    self.say("Esa carpeta ya está en tu biblioteca", cx);
                    return;
                }
                all.extend(folders);
                self.set_local_folders(&id, all, cx);
                id
            }
            None => {
                let id = sources::unique_id(LOCAL_NAME, &self.sources.ids());
                let config = SourceConfig {
                    id: id.clone(),
                    name: LOCAL_NAME.to_string(),
                    settings: SourceSettings::Local(LocalSettings { folders }),
                };
                // Opening the index is quick, but it is a file read: do it away from the window.
                self.install_source(config, cx);
                id
            }
        };
        log::info!("local library {id}: folders changed");
    }

    /// Changes the folders of a local library and scans again.
    fn set_local_folders(&mut self, id: &str, folders: Vec<String>, cx: &mut Context<Self>) {
        let Some(config) = self.sources.configs.iter_mut().find(|config| config.id == id) else {
            return;
        };
        config.settings = SourceSettings::Local(LocalSettings { folders: folders.clone() });
        settings::save_sources(&self.sources.configs);
        if let Some(library) = self.sources.local_library(id) {
            library.set_roots(folders.iter().map(PathBuf::from).collect());
        }
        self.rescan_local(id, cx);
        cx.notify();
    }

    pub fn remove_music_folder(&mut self, id: &str, folder: &str, cx: &mut Context<Self>) {
        let Some(SourceSettings::Local(local)) = self.sources.config(id).map(|config| config.settings.clone()) else {
            return;
        };
        let rest: Vec<String> = local.folders.into_iter().filter(|other| other != folder).collect();
        self.cancel_scan(id);
        self.set_local_folders(id, rest, cx);
    }

    pub fn cancel_scan(&mut self, id: &str) {
        if let Some(scan) = self.sources.scans.get(id) {
            scan.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Looks at the folders again, reading only the files that changed. The progress shows in the
    /// sheet and the scan can be cancelled.
    pub fn rescan_local(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(library) = self.sources.local_library(id) else {
            return;
        };
        if self.sources.scans.contains_key(id) {
            return;
        }
        if library.roots().is_empty() {
            self.sources.reports.insert(id.to_string(), "Agrega una carpeta para empezar".into());
            cx.notify();
            return;
        }
        self.sources.scan_generation += 1;
        let generation = self.sources.scan_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(ScanCounters::default());
        self.sources.scans.insert(
            id.to_string(),
            ScanState { done: 0, total: 0, cancel: cancel.clone(), generation },
        );
        self.sources.reports.remove(id);
        cx.notify();

        let poll_id = id.to_string();
        let answers = {
            let counters = counters.clone();
            // A dedicated thread, not the background executor: a rescan reads the disk and the
            // tags for minutes, and must not hold one of its workers. Progress and cancellation
            // still go through the same `AtomicBool` and counters the sheet reads.
            let (sender, receiver) = std::sync::mpsc::channel();
            let result = std::thread::Builder::new()
                .name(format!("local-rescan-{id}"))
                .spawn(move || {
                    let result = library.rescan(&cancel, &mut |progress| {
                        counters.done.store(progress.done, Ordering::Relaxed);
                        let total =
                            if matches!(progress.phase, ScanPhase::Reading) { progress.total } else { 0 };
                        counters.total.store(total, Ordering::Relaxed);
                    });
                    let _ = sender.send(result);
                });
            if result.is_err() {
                log::warn!("local library {id}: the rescan thread could not start");
                self.sources.scans.remove(&poll_id);
                self.sources
                    .reports
                    .insert(poll_id, "No se pudo iniciar el escaneo".into());
                cx.notify();
                return;
            }
            receiver
        };
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SCAN_POLL).await;
                let running = this.update(cx, |model, cx| match model.sources.scans.get_mut(&poll_id) {
                    Some(scan) if scan.generation == generation => {
                        scan.done = counters.done.load(Ordering::Relaxed);
                        scan.total = counters.total.load(Ordering::Relaxed);
                        match answers.try_recv() {
                            Ok(result) => {
                                model.scan_finished(&poll_id, generation, result, cx);
                                false
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => {
                                cx.notify();
                                true
                            }
                            // The thread died without answering: stop waiting instead of polling
                            // forever.
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                model.sources.scans.remove(&poll_id);
                                model.sources.reports.insert(
                                    poll_id.clone(),
                                    "El escaneo se interrumpió".into(),
                                );
                                cx.notify();
                                false
                            }
                        }
                    }
                    _ => false,
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn scan_finished(
        &mut self,
        id: &str,
        generation: u64,
        result: Result<ScanReport, play_local::LocalError>,
        cx: &mut Context<Self>,
    ) {
        if self.sources.scans.get(id).is_none_or(|scan| scan.generation != generation) {
            return;
        }
        self.sources.scans.remove(id);
        let songs = self.sources.local_library(id).map_or(0, |library| library.stats().tracks);
        let text = match result {
            Ok(report) => {
                log::info!(
                    "local library {id}: {} added, {} updated, {} removed, {} failed",
                    report.added,
                    report.updated,
                    report.removed,
                    report.failed.len()
                );
                scan_summary(&report, songs)
            }
            Err(error) => error.to_string(),
        };
        self.sources.reports.insert(id.to_string(), text);
        self.source_content_changed(id, cx);
        self.refresh_source_status(cx);
        self.start_watcher(id, cx);
        cx.notify();
    }

    /// Starts watching the folders of a local source once its rescan is done, so files added,
    /// removed or renamed rescan by themselves. At most one watcher per source: starting it again
    /// is a no-op, and the watcher only runs while the source is local, enabled and built.
    fn start_watcher(&mut self, id: &str, cx: &mut Context<Self>) {
        let kind = self.sources.config(id).map(|config| config.kind());
        if !may_watch(
            kind,
            sources::is_enabled(&self.prefs, id),
            self.sources.local_library(id).is_some(),
            self.sources.watchers.contains_key(id),
        ) {
            return;
        }
        let Some(library) = self.sources.local_library(id) else {
            return;
        };
        // The callback runs on the watcher's thread, where there is no `cx`: it hands the events
        // over through a channel and a timer task picks them up on the UI thread.
        let (sender, events) = std::sync::mpsc::channel();
        let watcher = library.watch(move |event| {
            let _ = sender.send(event);
        });
        if !watcher.is_active() {
            log::warn!("local library {id}: the folder watcher could not start");
            return;
        }
        self.sources.watchers.insert(id.to_string(), watcher);
        let watched = id.to_string();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(WATCH_POLL).await;
                let running = this.update(cx, |model, cx| {
                    if !model.sources.watchers.contains_key(&watched) {
                        return false;
                    }
                    let mut stopped: Option<String> = None;
                    while let Ok(event) = events.try_recv() {
                        match event {
                            WatchEvent::Rescanned(report) => {
                                model.watch_rescanned(&watched, &report, cx);
                            }
                            WatchEvent::Stopped(message) => stopped = Some(message),
                        }
                    }
                    if let Some(message) = stopped {
                        log::warn!("local library {watched}: watching stopped: {message}");
                        model.sources.watchers.remove(&watched);
                        model.sources.reports.insert(watched.clone(), message);
                        model.refresh_source_status(cx);
                        cx.notify();
                        return false;
                    }
                    true
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// What a folder watcher found: the lists of that source load again, like after a manual
    /// scan, and the sheet says what changed.
    fn watch_rescanned(&mut self, id: &str, report: &ScanReport, cx: &mut Context<Self>) {
        log::info!(
            "local library {id}: watcher rescan: {} added, {} updated, {} removed, {} failed",
            report.added,
            report.updated,
            report.removed,
            report.failed.len()
        );
        let songs = self.sources.local_library(id).map_or(0, |library| library.stats().tracks);
        self.sources.reports.insert(id.to_string(), scan_summary(report, songs));
        self.source_content_changed(id, cx);
        self.refresh_source_status(cx);
        cx.notify();
    }

    // ------------------------------------------------------------ adding a source

    /// Builds a new source on a background thread and, when it is ready, adds it to the list, the
    /// hub and the file.
    fn install_source(&mut self, config: SourceConfig, cx: &mut Context<Self>) {
        let gain = self.sources.replay_gain;
        let id = config.id.clone();
        let name = config.name.clone();
        let for_build = config.clone();
        cx.spawn(async move |this, cx| {
            let built = cx.background_spawn(async move { providers::build_source(&for_build, gain) }).await;
            this.update(cx, |model, cx| {
                match model.sources.configs.iter_mut().find(|other| other.id == id) {
                    Some(existing) => *existing = config,
                    None => model.sources.configs.push(config),
                }
                settings::save_sources(&model.sources.configs);
                model.update_prefs(|prefs| sources::set_enabled(prefs, &id, built_kind(&built), true), cx);
                let is_local = built.local.is_some();
                model.sources.built.insert(id.clone(), built);
                model.rebuild_hub(cx);
                model.refresh_source_status(cx);
                if is_local {
                    model.rescan_local(&id, cx);
                }
                model.say(format!("«{name}» quedó en tus fuentes"), cx);
            })
            .ok();
        })
        .detach();
    }

    // ------------------------------------------------------------ the Subsonic form

    pub fn open_subsonic_form(&mut self, editing: Option<String>, cx: &mut Context<Self>) {
        self.clear_form(cx);
        let kept = editing.as_deref().and_then(|id| match self.sources.config(id).cloned() {
            Some(SourceConfig { name, settings: SourceSettings::Subsonic(kept), .. }) => Some((name, kept)),
            _ => None,
        });
        if let Some((name, kept)) = &kept {
            let form = &self.sources.form;
            form.name.update(cx, |field, cx| field.set_text(name.clone(), cx));
            form.url.update(cx, |field, cx| field.set_text(kept.base_url.clone(), cx));
            form.username.update(cx, |field, cx| field.set_text(kept.username.clone(), cx));
        }
        let form = &mut self.sources.form;
        form.editing = kept.as_ref().and(editing.clone());
        if let Some((_, kept)) = kept {
            form.auth = kept.auth;
            form.allow_invalid_certs = kept.allow_invalid_certs;
            form.replay_gain = kept.replay_gain;
        } else {
            form.replay_gain = self.sources.replay_gain;
        }
        self.sources.screen = Screen::Form;
        if let Some(id) = form_editing(&self.sources) {
            // Whether there is a secret to keep is asked of the keyring away from the window.
            cx.spawn(async move |this, cx| {
                let found = cx
                    .background_spawn({
                        let id = id.clone();
                        async move { play_account::load_provider_secret(&id).is_ok_and(|secret| secret.is_some()) }
                    })
                    .await;
                this.update(cx, |model, cx| {
                    if form_editing(&model.sources).as_deref() == Some(id.as_str()) {
                        model.sources.form.has_secret = found;
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    /// Leaves the form: it forgets what was typed, the secret included.
    pub fn close_form(&mut self, cx: &mut Context<Self>) {
        self.clear_form(cx);
        self.sources.screen = Screen::List;
        cx.notify();
    }

    fn clear_form(&mut self, cx: &mut Context<Self>) {
        let form = &mut self.sources.form;
        form.editing = None;
        form.has_secret = false;
        form.auth = AuthKind::Password;
        form.allow_invalid_certs = false;
        form.errors = FormErrors::default();
        form.test = TestState::Idle;
        form.saving = false;
        form.test_generation += 1;
        let fields = [&form.name, &form.url, &form.username, &form.password, &form.api_key];
        for field in fields {
            field.update(cx, |field, cx| {
                field.set_text("", cx);
                field.set_error(None, cx);
            });
        }
    }

    /// What is typed in the form right now.
    fn form_values(&self, cx: &App) -> SubsonicForm {
        let form = &self.sources.form;
        let secret_field = match form.auth {
            AuthKind::Password => &form.password,
            AuthKind::ApiKey => &form.api_key,
        };
        SubsonicForm {
            name: form.name.read(cx).text().to_string(),
            url: form.url.read(cx).text().to_string(),
            username: form.username.read(cx).text().to_string(),
            secret: secret_field.read(cx).text().to_string(),
            auth: form.auth,
            allow_invalid_certs: form.allow_invalid_certs,
            replay_gain: form.replay_gain,
        }
    }

    /// Checks the form and shows what is wrong next to each field. `true` when it is fine.
    fn check_form(&mut self, values: &SubsonicForm, cx: &mut Context<Self>) -> bool {
        let keep_secret = self.sources.form.editing.is_some() && self.sources.form.has_secret;
        let errors = sources::validate(values, keep_secret);
        let form = &self.sources.form;
        let show = |field: &Entity<TextField>, error: Option<&'static str>, cx: &mut Context<Self>| {
            field.update(cx, |field, cx| field.set_error(error.map(Into::into), cx));
        };
        show(&form.url, errors.url, cx);
        show(&form.username, errors.username, cx);
        let secret_field = match values.auth {
            AuthKind::Password => form.password.clone(),
            AuthKind::ApiKey => form.api_key.clone(),
        };
        show(&secret_field, errors.secret, cx);
        let fine = errors.is_empty();
        self.sources.form.errors = errors;
        cx.notify();
        fine
    }

    /// "Probar conexión": asks the server who it is, on a background thread.
    pub fn test_subsonic(&mut self, cx: &mut Context<Self>) {
        if matches!(self.sources.form.test, TestState::Testing) || self.sources.form.saving {
            return;
        }
        let values = self.form_values(cx);
        if !self.check_form(&values, cx) {
            self.sources.form.test = TestState::Idle;
            return;
        }
        self.sources.form.test_generation += 1;
        let generation = self.sources.form.test_generation;
        self.sources.form.test = TestState::Testing;
        cx.notify();
        let editing = self.sources.form.editing.clone();
        cx.spawn(async move |this, cx| {
            let (auth, allow_invalid) = (values.auth, values.allow_invalid_certs);
            let answer = cx
                .background_spawn(async move {
                    let mut secret = values.secret.clone();
                    if secret.trim().is_empty()
                        && let Some(id) = &editing
                        && let Ok(Some(saved)) = play_account::load_provider_secret(id)
                    {
                        secret = saved.expose().to_string();
                    }
                    let settings = sources::subsonic_settings(&values);
                    let config = sources::subsonic_config(&settings, &secret);
                    // The id is only a label here: nothing is added to the hub.
                    SubsonicProvider::new("prueba", sources::display_name(&values), config)
                        .and_then(|provider| provider.connect())
                })
                .await;
            this.update(cx, |model, cx| {
                if model.sources.form.test_generation != generation {
                    return;
                }
                model.sources.form.test = match answer {
                    Ok(info) => TestState::Passed(server_text(&info)),
                    Err(error) => TestState::Failed(test_error_text(&error, auth, allow_invalid)),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// "Guardar": the secret goes to the keyring from a background thread, then the server joins
    /// the list and the hub.
    pub fn save_subsonic(&mut self, cx: &mut Context<Self>) {
        if self.sources.form.saving {
            return;
        }
        let values = self.form_values(cx);
        if !self.check_form(&values, cx) {
            return;
        }
        let editing = self.sources.form.editing.clone();
        let id = editing.clone().unwrap_or_else(|| sources::unique_id(&sources::display_name(&values), &self.sources.ids()));
        let config = SourceConfig {
            id: id.clone(),
            name: sources::display_name(&values),
            settings: SourceSettings::Subsonic(sources::subsonic_settings(&values)),
        };
        self.sources.form.saving = true;
        self.sources.form.test_generation += 1;
        cx.notify();
        let secret = values.secret.clone();
        // The secret leaves the field now: from here on only the background thread holds it.
        for field in self.sources.secret_fields() {
            field.update(cx, |field, cx| field.set_text("", cx));
        }
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_spawn({
                    let id = id.clone();
                    async move {
                        if secret.trim().is_empty() {
                            return Ok(());
                        }
                        play_account::save_provider_secret(&id, secret.trim())
                    }
                })
                .await;
            this.update(cx, |model, cx| {
                model.sources.form.saving = false;
                match saved {
                    Ok(()) => {
                        model.close_form(cx);
                        model.install_source(config, cx);
                    }
                    Err(err) => {
                        log::warn!("source {id}: the secret could not be saved ({err})");
                        model.sources.form.test = TestState::Failed(
                            "No se pudo guardar la contraseña en el llavero. Vuelve a escribirla e inténtalo de nuevo."
                                .to_string(),
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Wires the fields of the form: Enter saves it and Escape goes back to the list. Called once
    /// from [`Model::new`].
    pub fn watch_source_fields(&mut self, cx: &mut Context<Self>) {
        let form = &self.sources.form;
        let fields = [form.name.clone(), form.url.clone(), form.username.clone(), form.password.clone(), form.api_key.clone()];
        for field in fields {
            cx.subscribe(&field, |model, _, event: &TextFieldEvent, cx| match event {
                TextFieldEvent::Submitted(_) => model.save_subsonic(cx),
                TextFieldEvent::Cancelled => model.close_form(cx),
                TextFieldEvent::Changed(_) => {}
            })
            .detach();
        }
    }

    // ------------------------------------------------------------ sound

    /// The normalization segments: 0 off, 1 per song, 2 per album. The choice reaches the
    /// servers and libraries that are already open, so the next song uses it.
    pub fn set_normalization(&mut self, choice: usize, cx: &mut Context<Self>) {
        let gain = match choice {
            1 => Some(GainChoice::Track),
            2 => Some(GainChoice::Album),
            _ => None,
        };
        self.update_prefs(|prefs| prefs.audio.normalize = gain.is_some(), cx);
        let Some(gain) = gain else {
            return;
        };
        if gain == self.sources.replay_gain {
            return;
        }
        self.sources.replay_gain = gain;
        settings::save_replay_gain(gain);
        for config in &mut self.sources.configs {
            if let SourceSettings::Subsonic(kept) = &mut config.settings {
                kept.replay_gain = gain;
            }
        }
        settings::save_sources(&self.sources.configs);
        for built in self.sources.built.values() {
            if let Some(subsonic) = &built.subsonic {
                subsonic.set_replay_gain(gain.subsonic());
            }
            if let Some(local) = &built.local {
                local.set_gain_mode(gain.local());
            }
        }
    }

    /// 0 off, 1 per song, 2 per album.
    pub fn normalization_choice(&self) -> usize {
        match (self.prefs.audio.normalize, self.sources.replay_gain) {
            (false, _) => 0,
            (true, GainChoice::Track) => 1,
            (true, GainChoice::Album) => 2,
        }
    }
}

fn form_editing(state: &SourcesState) -> Option<String> {
    state.form.editing.clone()
}

fn built_kind(built: &Built) -> &'static str {
    if built.local.is_some() {
        KIND_LOCAL
    } else {
        KIND_SUBSONIC
    }
}

// ---------------------------------------------------------------- the sheet

/// An element id made at run time.
fn eid(text: String) -> SharedString {
    text.into()
}

fn muted(s: &Scheme) -> gpui::Hsla {
    s.on_surface_variant
}

/// The sheet that is up, as an element for the dialog layer.
pub fn dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let screen = model.read(cx).sources.screen;
    match screen {
        Screen::List => list_dialog(model, cx),
        Screen::Form => form_dialog(model, cx),
    }
}

fn close(model: &Entity<Model>) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let model = model.clone();
    move |_, _, cx| model.update(cx, |model, cx| model.close_sources(cx))
}

fn list_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (rows, loading) = {
        let state = model.read(cx);
        (sources::rows(&state.prefs, &state.sources.configs), state.sources.loading)
    };
    let last = rows.len().saturating_sub(1);

    let mut cards = div().flex().flex_col().gap(px(10.));
    for (index, row) in rows.iter().enumerate() {
        cards = cards.child(source_card(model, row, index == 0, index == last, &s, cx));
    }
    if rows.iter().all(|row| row.built_in) && !loading {
        cards = cards.child(
            div()
                .p(px(16.))
                .rounded(px(20.))
                .bg(s.surface_container)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().type_emphasized(TITLE_MEDIUM).text_color(s.on_surface).child("Escucha lo tuyo"))
                .child(
                    div()
                        .type_style(BODY_MEDIUM)
                        .text_color(muted(&s))
                        .child("Agrega tu servidor Navidrome o una carpeta de música de tu equipo."),
                ),
        );
    }

    let add_server = {
        let model = model.clone();
        Button::new("sources-add-server", "Agregar servidor").tonal().icon(icon("server")).on_click(
            move |_, _, cx| {
                model.update(cx, |model, cx| model.open_subsonic_form(None, cx));
            },
        )
    };
    let add_folder = {
        let model = model.clone();
        Button::new("sources-add-folder", "Agregar carpeta")
            .tonal()
            .icon("folder-plus")
            .on_click(move |_, _, cx| {
                model.update(cx, |model, cx| model.pick_music_folders(cx));
            })
    };

    Dialog::new("sources-sheet")
        .on_dismiss(close(model))
        .icon(icon("server"))
        .title("Fuentes de música")
        .width(px(640.))
        .child(
            div()
                .type_style(BODY_MEDIUM)
                .text_color(muted(&s))
                .child("La de arriba es la primera que se prueba para sonar y la que muestran Inicio y Buscar."),
        )
        .when(loading, |dialog| {
            dialog.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(LoadingIndicator::new().size(px(20.)))
                    .child(div().type_style(BODY_MEDIUM).text_color(muted(&s)).child("Cargando tus fuentes…")),
            )
        })
        .child(div().id("sources-scroll").max_h(px(430.)).overflow_y_scroll().child(cards))
        .action(add_folder)
        .action(add_server)
        .action(Button::new("sources-close", "Listo").filled().on_click(close(model)))
        .into_any_element()
}

/// One source: who it is, how it is doing, its switch, its quality cap and what can be done to it.
fn source_card(
    model: &Entity<Model>,
    row: &SourceRow,
    first: bool,
    last: bool,
    s: &Scheme,
    cx: &mut App,
) -> AnyElement {
    let (status, detail, removing, scanning, folders, report) = {
        let state = model.read(cx);
        let status = state.source_status(row);
        let config = state.sources.config(&row.id);
        let detail = match (row.kind.as_str(), config.map(|config| &config.settings)) {
            (KIND_LOCAL, _) => state
                .sources
                .local_library(&row.id)
                .map(|library| library.stats().tracks)
                .filter(|songs| *songs > 0)
                .map(songs_text),
            (KIND_SUBSONIC, Some(SourceSettings::Subsonic(kept))) => Some(kept.base_url.clone()),
            (_, _) if row.built_in => Some(
                if state.account.signed_in { "con tu cuenta" } else { "sin cuenta" }.to_string(),
            ),
            _ => None,
        };
        let folders = match config.map(|config| &config.settings) {
            Some(SourceSettings::Local(local)) => local.folders.clone(),
            _ => Vec::new(),
        };
        (
            status,
            detail,
            state.sources.removing.as_deref() == Some(row.id.as_str()),
            state.sources.scans.contains_key(&row.id),
            folders,
            state.sources.reports.get(&row.id).cloned(),
        )
    };

    let status_text = if row.enabled || row.built_in { status.text() } else { "Desactivada".to_string() };
    let status_color = match status {
        SourceStatus::NeedsLogin | SourceStatus::Unavailable if row.enabled => s.error,
        SourceStatus::Connected | SourceStatus::Scanning { .. } if row.enabled => s.primary,
        _ => muted(s),
    };
    let subtitle_icon = match row.kind.as_str() {
        KIND_LOCAL => "folder",
        KIND_SUBSONIC => "server",
        _ => "music",
    };
    let id = row.id.clone();

    let switch = (!row.built_in).then(|| {
        let model = model.clone();
        let id = id.clone();
        Switch::new(eid(format!("source-on-{id}")), row.enabled).on_toggle(move |on, _, cx| {
            model.update(cx, |model, cx| model.set_source_enabled(&id, on, cx));
        })
    });

    let header = div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .size(px(40.))
                .flex_none()
                .rounded(px(20.))
                .bg(s.primary_container)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon(subtitle_icon)).size(px(20.)).color(s.on_primary_container)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().type_emphasized(TITLE_MEDIUM).text_color(s.on_surface).child(crate::ellipsis::ellipsis(row.name.clone())))
                .child(
                    div()
                        .flex()
                        .type_style(BODY_SMALL)
                        .truncate()
                        .child(div().text_color(status_color).child(status_text.clone()))
                        .when_some(detail.filter(|_| row.enabled), |line, detail| {
                            line.child(div().text_color(muted(s)).child(format!(" · {detail}")))
                        }),
                ),
        )
        .when_some(switch, |header, switch| header.child(switch));

    let quality = {
        let model = model.clone();
        let id = id.clone();
        SegmentedButtons::new(
            eid(format!("source-quality-{id}")),
            sources::CAP_CHOICES.map(|quality| Segment::label(sources::quality_name(quality))),
            sources::cap_index(row.max_quality),
        )
        .dense(true)
        .on_change(move |index, _, cx| {
            let quality = sources::cap_from_index(index);
            model.update(cx, |model, cx| model.set_source_quality(&id, quality, cx));
        })
    };
    let quality_row = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child("Calidad máxima"))
                .child(div().type_style(BODY_SMALL).text_color(muted(s)).child("Nunca pide más que esto a esta fuente")),
        )
        .child(quality);

    let mut actions = div().flex().items_center().gap(px(4.));
    actions = actions
        .child(
            IconButton::new(eid(format!("source-up-{id}")), icon("arrow-up"))
                .size(px(36.))
                .tooltip("Subir")
                .disabled(first)
                .on_click({
                    let (model, id) = (model.clone(), id.clone());
                    move |_, _, cx| model.update(cx, |model, cx| model.move_source(&id, true, cx))
                }),
        )
        .child(
            IconButton::new(eid(format!("source-down-{id}")), icon("arrow-down"))
                .size(px(36.))
                .tooltip("Bajar")
                .disabled(last)
                .on_click({
                    let (model, id) = (model.clone(), id.clone());
                    move |_, _, cx| model.update(cx, |model, cx| model.move_source(&id, false, cx))
                }),
        )
        .child(div().flex_1());

    if row.kind == KIND_SUBSONIC {
        let needs_login = matches!(status, SourceStatus::NeedsLogin);
        let edit = {
            let (model, id) = (model.clone(), id.clone());
            let button = Button::new(eid(format!("source-edit-{id}")), if needs_login { "Iniciar sesión" } else { "Editar" });
            (if needs_login { button.tonal() } else { button.text() })
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.open_subsonic_form(Some(id.clone()), cx)))
        };
        actions = actions.child(edit);
    }
    if row.kind == KIND_LOCAL {
        let button = if scanning {
            let (model, id) = (model.clone(), id.clone());
            Button::new(eid(format!("source-cancel-{id}")), "Cancelar escaneo")
                .tonal()
                .on_click(move |_, _, cx| model.update(cx, |model, _| model.cancel_scan(&id)))
        } else {
            let (model, id) = (model.clone(), id.clone());
            Button::new(eid(format!("source-rescan-{id}")), "Actualizar biblioteca")
                .tonal()
                .icon("refresh")
                .disabled(!row.enabled || folders.is_empty())
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.rescan_local(&id, cx)))
        };
        actions = actions.child(button);
    }
    if !row.built_in {
        let (model, id) = (model.clone(), id.clone());
        let remove = if removing {
            Button::new(eid(format!("source-remove-{id}")), "¿Quitar? Toca de nuevo").filled()
        } else {
            Button::new(eid(format!("source-remove-{id}")), "Quitar").text()
        };
        actions = actions.child(remove.on_click(move |_, _, cx| model.update(cx, |model, cx| model.remove_source(&id, cx))));
    }

    let scan = match status {
        SourceStatus::Scanning { done, total } => Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .when(total > 0, |block| {
                    block.child(LinearProgress::new(eid(format!("source-scan-{id}")), done as f32 / total as f32))
                })
                .child(div().type_style(BODY_SMALL).text_color(muted(s)).child(status.text())),
        ),
        _ => None,
    };

    let folder_list = (row.kind == KIND_LOCAL).then(|| {
        let mut list = div().flex().flex_col().gap(px(2.));
        if folders.is_empty() {
            list = list.child(
                div()
                    .type_style(BODY_MEDIUM)
                    .text_color(muted(s))
                    .child("Todavía no hay carpetas. Usa «Agregar carpeta»."),
            );
        }
        for (index, folder) in folders.iter().enumerate() {
            let (model, folder_path) = (model.clone(), folder.clone());
            let id = id.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(Icon::new("folder").size(px(16.)).color(muted(s)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .type_style(BODY_MEDIUM)
                            .text_color(s.on_surface)
                            .child(crate::ellipsis::ellipsis(sources::short_path(folder, 70))),
                    )
                    .child(
                        IconButton::new(eid(format!("source-folder-{id}-{index}")), "trash")
                            .size(px(32.))
                            .tooltip("Quitar carpeta")
                            .on_click(move |_, _, cx| {
                                model.update(cx, |model, cx| model.remove_music_folder(&id, &folder_path, cx))
                            }),
                    ),
            );
        }
        if let Some(report) = report.clone().filter(|_| !scanning) {
            list = list.child(div().pt(px(4.)).type_style(BODY_SMALL).text_color(muted(s)).child(report));
        }
        list
    });

    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .p(px(16.))
        .rounded(px(20.))
        .bg(s.surface_container)
        .child(header)
        .child(quality_row)
        .when_some(scan, |card, scan| card.child(scan))
        .when_some(folder_list, |card, list| card.child(list))
        .child(actions)
        .into_any_element()
}

fn form_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let state = model.read(cx);
    let form = &state.sources.form;
    let (editing, auth, allow_invalid, gain, test, saving) = (
        form.editing.is_some(),
        form.auth,
        form.allow_invalid_certs,
        form.replay_gain,
        form.test.clone(),
        form.saving,
    );
    let (name, url, username, password, api_key) =
        (form.name.clone(), form.url.clone(), form.username.clone(), form.password.clone(), form.api_key.clone());
    let keep_hint = editing && form.has_secret;

    let auth_choice = SegmentedButtons::new(
        "source-auth",
        [Segment::label("Contraseña"), Segment::label("Clave de API")],
        match auth {
            AuthKind::Password => 0,
            AuthKind::ApiKey => 1,
        },
    )
    .on_change({
        let model = model.clone();
        move |index, _, cx| {
            model.update(cx, |model, cx| {
                model.sources.form.auth = if index == 1 { AuthKind::ApiKey } else { AuthKind::Password };
                model.sources.form.test = TestState::Idle;
                cx.notify();
            })
        }
    });

    let gain_choice = SegmentedButtons::new(
        "source-gain",
        [Segment::label("Por canción"), Segment::label("Por álbum")],
        match gain {
            GainChoice::Track => 0,
            GainChoice::Album => 1,
        },
    )
    .dense(true)
    .on_change({
        let model = model.clone();
        move |index, _, cx| {
            model.update(cx, |model, cx| {
                model.sources.form.replay_gain = if index == 1 { GainChoice::Album } else { GainChoice::Track };
                cx.notify();
            })
        }
    });

    let certs = Switch::new("source-certs", allow_invalid).on_toggle({
        let model = model.clone();
        move |on, _, cx| {
            model.update(cx, |model, cx| {
                model.sources.form.allow_invalid_certs = on;
                model.sources.form.test = TestState::Idle;
                cx.notify();
            })
        }
    });

    let setting = |title: &'static str, help: &'static str, control: AnyElement| {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child(title))
                    .child(div().type_style(BODY_SMALL).text_color(muted(&s)).child(help)),
            )
            .child(control)
    };

    let result = match &test {
        TestState::Idle => None,
        TestState::Testing => Some(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(LoadingIndicator::new().size(px(20.)))
                .child(div().type_style(BODY_MEDIUM).text_color(muted(&s)).child("Probando conexión…"))
                .into_any_element(),
        ),
        TestState::Passed(text) => Some(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .p(px(12.))
                .rounded(px(16.))
                .bg(s.primary_container)
                .child(Icon::new("check").size(px(18.)).color(s.on_primary_container))
                .child(div().flex_1().type_style(BODY_MEDIUM).text_color(s.on_primary_container).child(text.clone()))
                .into_any_element(),
        ),
        TestState::Failed(text) => Some(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .p(px(12.))
                .rounded(px(16.))
                .bg(s.error_container)
                .child(Icon::new("alert").size(px(18.)).color(s.on_error_container))
                .child(div().flex_1().type_style(BODY_MEDIUM).text_color(s.on_error_container).child(text.clone()))
                .into_any_element(),
        ),
    };

    let fields = div()
        .id("source-form-scroll")
        .max_h(px(440.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(AnyView::from(name))
        .child(AnyView::from(url))
        .child(div().flex().flex_col().gap(px(6.)).child(div().type_style(LABEL_MEDIUM).text_color(s.on_surface).child("Cómo entras")).child(auth_choice))
        .when(auth == AuthKind::Password, |col| col.child(AnyView::from(username)))
        .child(AnyView::from(if auth == AuthKind::Password { password } else { api_key }))
        .when(keep_hint, |col| {
            col.child(
                div().type_style(BODY_SMALL).text_color(muted(&s)).child("Déjalo vacío para conservar el que ya está guardado."),
            )
        })
        .child(setting(
            "Aceptar certificados no válidos",
            "Solo para servidores tuyos con certificado propio.",
            certs.into_any_element(),
        ))
        .child(setting("Normalizar volumen", "Con ReplayGain, si el servidor lo trae.", gain_choice.into_any_element()))
        .when_some(result, |col, result| col.child(result));

    let back = {
        let model = model.clone();
        Button::new("source-cancel", "Cancelar").on_click(move |_, _, cx| model.update(cx, |model, cx| model.close_form(cx)))
    };
    let test_button = {
        let model = model.clone();
        Button::new("source-test", "Probar conexión")
            .tonal()
            .disabled(matches!(test, TestState::Testing) || saving)
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.test_subsonic(cx)))
    };
    let save = {
        let model = model.clone();
        Button::new("source-save", if saving { "Guardando…" } else { "Guardar" })
            .filled()
            .disabled(saving)
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.save_subsonic(cx)))
    };

    Dialog::new("source-form")
        .on_dismiss(close(model))
        .icon(icon("server"))
        .title(if editing { "Editar servidor" } else { "Agregar servidor" })
        .width(px(520.))
        .child(
            div()
                .type_style(BODY_MEDIUM)
                .text_color(muted(&s))
                .child("Funciona con Navidrome y con cualquier servidor Subsonic. La contraseña se guarda en el llavero del sistema."),
        )
        .child(fields)
        .action(back)
        .action(test_button)
        .action(save)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use play_provider::ProviderStatus;

    fn report(added: usize, updated: usize, removed: usize) -> ScanReport {
        ScanReport { added, updated, removed, ..ScanReport::default() }
    }

    #[test]
    fn a_scan_is_summed_up_in_a_sentence() {
        assert_eq!(scan_summary(&report(0, 0, 0), 120), "Sin cambios · 120 canciones");
        assert_eq!(scan_summary(&report(120, 0, 0), 120), "120 canciones · 120 nuevas");
        assert_eq!(scan_summary(&report(3, 2, 1), 500), "500 canciones · 3 nuevas, 2 actualizadas, 1 quitadas");
        assert_eq!(scan_summary(&report(1, 0, 0), 1), "1 canción · 1 nuevas");
        let cancelled = ScanReport { cancelled: true, ..ScanReport::default() };
        assert_eq!(scan_summary(&cancelled, 40), "Escaneo cancelado · 40 canciones");
    }

    #[test]
    fn files_that_could_not_be_read_and_missing_folders_are_said() {
        let mut broken = report(0, 0, 0);
        broken.failed = vec![
            play_local::ScanFailure { path: "/m/a.mp3".into(), reason: "dañado".into() },
            play_local::ScanFailure { path: "/m/b.mp3".into(), reason: "dañado".into() },
        ];
        broken.unreadable_roots = vec!["/Volumes/disco".into()];
        let text = scan_summary(&broken, 10);
        assert!(text.contains("2 archivos no se pudieron leer"), "{text}");
        assert!(text.contains("Una carpeta no está disponible"), "{text}");
        // The path of the broken file or folder is not in the sentence.
        assert!(!text.contains("/m/a.mp3") && !text.contains("disco"), "{text}");
    }

    #[test]
    fn the_server_says_who_it_is() {
        let navidrome = ServerInfo {
            server_type: Some("navidrome".into()),
            server_version: Some("0.53.3".into()),
            api_version: Some("1.16.1".into()),
            open_subsonic: true,
            extensions: Vec::new(),
        };
        assert_eq!(server_text(&navidrome), "Conectado a Navidrome 0.53.3 (OpenSubsonic)");
        let old = ServerInfo { server_type: Some("airsonic".into()), ..ServerInfo::default() };
        assert_eq!(server_text(&old), "Conectado a Airsonic");
        assert_eq!(server_text(&ServerInfo::default()), "Conectado al servidor");
    }

    #[test]
    fn a_failed_test_says_what_to_change() {
        let password = test_error_text(&ProviderError::SignedOut, AuthKind::Password, false);
        assert!(password.contains("usuario o la contraseña"), "{password}");
        let key = test_error_text(&ProviderError::SignedOut, AuthKind::ApiKey, false);
        assert!(key.contains("clave de API"), "{key}");
        let offline = test_error_text(&ProviderError::Network("sin respuesta".into()), AuthKind::Password, false);
        assert!(offline.contains("Problema de conexión") && offline.contains("certificado"), "{offline}");
        // With invalid certificates already accepted the hint would only mislead.
        let accepted = test_error_text(&ProviderError::Network("sin respuesta".into()), AuthKind::Password, true);
        assert!(!accepted.contains("certificado"), "{accepted}");
        let other = test_error_text(&ProviderError::Other("el servidor respondió con el error 70".into()), AuthKind::Password, false);
        assert_eq!(other, "Algo salió mal: el servidor respondió con el error 70.");
    }

    #[test]
    fn plurals_in_spanish() {
        assert_eq!(plural(1, "archivo"), "1 archivo");
        assert_eq!(plural(2, "archivo"), "2 archivos");
        assert_eq!(songs_text(0), "0 canciones");
        assert_eq!(songs_text(1), "1 canción");
    }

    #[test]
    fn only_an_enabled_local_library_without_a_watcher_is_watched() {
        // A local source, enabled and built, with no watcher yet: watch it.
        assert!(may_watch(Some(KIND_LOCAL), true, true, false));
        // A second watcher never starts while one runs.
        assert!(!may_watch(Some(KIND_LOCAL), true, true, true));
        // Turned off, removed (no kind) or not built yet: nothing to watch.
        assert!(!may_watch(Some(KIND_LOCAL), false, true, false));
        assert!(!may_watch(None, true, true, false));
        assert!(!may_watch(Some(KIND_LOCAL), true, false, false));
        // A server is never watched: it has no folders.
        assert!(!may_watch(Some(KIND_SUBSONIC), true, true, false));
    }

    #[test]
    fn the_built_kind_follows_the_handle() {
        // `Built` has no constructor outside the providers: the kind comes from the local handle.
        let unusable = providers::UnusableSource::new("casa", KIND_SUBSONIC, "Casa", ProviderStatus::SignedOut);
        let built = Built { provider: Arc::new(unusable), subsonic: None, local: None };
        assert_eq!(built_kind(&built), KIND_SUBSONIC);
    }
}
