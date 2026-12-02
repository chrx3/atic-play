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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use gpui::{
    AnyElement, AnyView, App, AppContext as _, ClickEvent, ClipboardItem, Context, Entity, Font,
    FontFeatures, FontStyle, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    PathPromptOptions, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_m3::{
    Banner, Button, Chip, Dialog, ExpandableCard, Icon, IconButton, LinearProgress, ListItem,
    LoadingIndicator, Scheme, Segment, SegmentedButtons, SettingRow, Switch, TextArea, TextField,
    TextFieldEvent, Theme, corner,
    theme::type_scale::{BODY_MEDIUM, BODY_SMALL, LABEL_MEDIUM, TITLE_MEDIUM, TypeScaleExt},
};
use play_external::{AuthStep, ConsentRequest, SandboxMode, sandbox_available};
use play_local::{LibraryWatcher, LocalLibrary, ScanPhase, ScanReport, WatchEvent};
use play_provider::{Prefs, ProviderError, Quality};
use play_subsonic::{ServerInfo, SubsonicProvider};

use crate::icons::icon;
use crate::listen;
use crate::model::Model;
use crate::providers::{self, Built, IMPORTED_ID, IMPORTED_NAME, YTM_ID};
use crate::settings;
use crate::sources::{
    self, AuthKind, ExternalSettings, ExternalSummary, FormErrors, GainChoice, ImportBusy, JellyfinForm,
    KIND_EXTERNAL, KIND_IMPORTED, KIND_JELLYFIN, KIND_LOCAL, KIND_SUBSONIC, LocalSettings, SourceConfig, SourceRow,
    SourceSettings, SourceStatus, SubsonicForm,
};

/// How often the sheet reads the progress of a scan.
const SCAN_POLL: Duration = Duration::from_millis(250);

/// How often the app picks up what the folder watchers saw.
const WATCH_POLL: Duration = Duration::from_millis(500);

/// The name the first folder gives to the local library.
const LOCAL_NAME: &str = "Biblioteca local";

/// How often the sheet picks up the progress of an own-library import.
const IMPORT_POLL: Duration = Duration::from_millis(300);

/// The loopback port the Spotify login listens on. Fixed, so the URI the user registers in their
/// dashboard app is always the same: `http://127.0.0.1:51234/callback`.
pub const SPOTIFY_PORT: u16 = 51234;

/// The loopback port the Tidal login listens on. Fixed, so the URI the user registers in their
/// developer app is always the same: `http://127.0.0.1:51235/callback`. When the portal does
/// not accept it, the sheet offers pasting the redirect address instead.
pub const TIDAL_PORT: u16 = 51235;

/// Progress messages of an own-library import thread, picked up by the sheet.
enum ImportMessage {
    /// The login url the user has to open.
    AuthUrl(String),
    /// How far the download or the enrichment got.
    Progress(ImportBusy),
    /// The import finished: the summary sentence for the sheet.
    Done(String),
    /// The import failed or was cancelled: words for the sheet.
    Failed(String),
}

/// The state of one own-library import (Spotify or Tidal). Secrets never land here: the client
/// id and the tokens travel from the field to the keyring inside the background thread.
#[derive(Clone, Debug, Default)]
pub struct ImportUi {
    /// The keyring holds a login.
    pub connected: bool,
    /// Whether the next import also completes ISRCs with MusicBrainz.
    pub enrich: bool,
    /// A connect or import thread is running.
    pub busy: Option<ImportBusy>,
    /// The browser url of the current login, to show and to open on demand.
    pub auth_url: Option<String>,
    /// What the last import brought.
    pub summary: Option<String>,
    /// The last failure, in words for the user.
    pub error: Option<String>,
    /// Cancelling the work: the second click on "Quitar" arms the removal of the import.
    pub confirm_disconnect: bool,
    /// Stops the running thread; the work ends as cancelled. Closing the sheet sets it too.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Which job the busy state belongs to: a thread that answers late never clears a newer job.
    pub job: u64,
    /// Tidal only: the `state` of the running login, to check a pasted redirect address.
    pub pending_state: Option<String>,
    /// Tidal only: a pasted redirect address for the login thread to use without the listener.
    pub pasted: Option<Arc<Mutex<Option<String>>>>,
}

/// Which own-library import a shared helper works for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportService {
    Spotify,
    Tidal,
}

impl ImportService {
    /// The keyring key of the service.
    fn secret_key(self) -> &'static str {
        match self {
            ImportService::Spotify => "spotify",
            ImportService::Tidal => "tidal",
        }
    }

    fn name(self) -> &'static str {
        match self {
            ImportService::Spotify => "Spotify",
            ImportService::Tidal => "Tidal",
        }
    }

    fn ui(self, sources: &mut SourcesState) -> &mut ImportUi {
        match self {
            ImportService::Spotify => &mut sources.spotify,
            ImportService::Tidal => &mut sources.tidal,
        }
    }
}

/// Which page of the sheet is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    List,
    Form,
}

/// Which tab of the list page is showing. It lives only in the sheet state: opening the
/// sheet always starts on `Sources`, unless a flow needs another one (consent shows `External`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourcesTab {
    #[default]
    Sources,
    Import,
    External,
}

/// Which server the form adds: the Subsonic one or the Jellyfin one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FormKind {
    #[default]
    Subsonic,
    Jellyfin,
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
    /// The server family the form adds or edits.
    pub kind: FormKind,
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

/// The guided login of one external adapter: what the adapter asked for.
#[derive(Clone)]
pub struct ExternalAuth {
    pub id: String,
    pub name: String,
    pub allow_browser_open: bool,
    /// Whether the adapter holds a login (`None` while asking).
    pub signed_in: Option<bool>,
    /// `Some(url)` when the adapter wants the user to open it; otherwise the field below.
    pub open_url: Option<String>,
    pub field_key: String,
    pub field_label: String,
    pub field_secret: bool,
    pub done: bool,
    pub busy: bool,
    pub error: Option<String>,
}

pub struct SourcesState {
    pub open: bool,
    pub screen: Screen,
    /// Which tab of the list page is showing. Never persisted: the sheet always opens on
    /// `Sources`, and flows that need another tab (the consent of an adapter) set it.
    pub tab: SourcesTab,
    /// Which source cards are open. Missing ids use the default: open when the source needs
    /// attention (an error or no session), closed otherwise. Never persisted.
    pub expanded: HashMap<String, bool>,
    /// What is kept in `settings.json` about the sources the user added.
    pub configs: Vec<SourceConfig>,
    /// The providers made from them, with the handles to change them while they run.
    built: HashMap<String, Built>,
    /// The read-only provider of the user's own imports ("Importadas"), loaded from
    /// `imported.json`. It never plays: the resolver matches its songs with the sources above.
    pub imported: Option<Arc<play_import::ImportedProvider>>,
    /// What the last import brought, as a sentence. `None` until something is imported.
    pub imported_summary: Option<String>,
    /// The Spotify import: login, download and enrichment.
    pub spotify: ImportUi,
    /// The Tidal import: login, download and enrichment, into the same "Importadas" provider.
    pub tidal: ImportUi,
    /// The user's own Spotify client id, typed here and saved to the keyring by the import thread.
    pub client_id: Entity<TextField>,
    /// The user's own Tidal client id, typed here and saved to the keyring by the import thread.
    pub tidal_client_id: Entity<TextField>,
    /// A Tidal redirect address pasted by hand, when the loopback listener misses the browser.
    pub tidal_paste: Entity<TextField>,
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
    /// What `discover` found in the adapters folder (never executed by discovery itself).
    pub external: Vec<ExternalSummary>,
    /// The adapters folder is being read.
    pub external_loading: bool,
    /// The adapter waiting for the consent dialog answer.
    pub consent: Option<ConsentRequest>,
    /// The "Entiendo y confío en este adaptador" switch of the consent dialog.
    pub consent_ack: bool,
    /// The approval and activation are running on a background thread.
    pub consent_busy: bool,
    /// The adapter whose guided login is open.
    pub external_auth: Option<ExternalAuth>,
    /// Installing an adapter folder: the thread is copying and validating it.
    pub installing: bool,
    /// Why installing the adapter folder failed, in words for the user.
    pub install_error: Option<String>,
    /// The adapter armed for uninstalling (first click asks, the second removes it).
    pub uninstalling: Option<String>,
    /// Whether the user turned the macOS Seatbelt sandbox of the adapters off.
    pub sandbox_off: bool,
    /// The value typed for the guided login field (cleared when the dialog closes).
    pub auth_secret: Entity<TextField>,
    pub auth_plain: Entity<TextField>,
    /// The adapter whose log is showing, and its text.
    pub logs: Option<(String, String)>,
    pub logs_loading: bool,
    /// The read-only text of the logs dialog (selectable).
    pub logs_field: Entity<TextArea>,
    /// The adapter being activated, deactivated or reactivated on a background thread.
    pub external_busy: Option<String>,
    status_generation: u64,
    scan_generation: u64,
    external_generation: u64,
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
            kind: FormKind::Subsonic,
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
            tab: SourcesTab::Sources,
            expanded: HashMap::new(),
            configs: settings::sources(),
            built: HashMap::new(),
            imported: None,
            imported_summary: None,
            spotify: ImportUi::default(),
            tidal: ImportUi::default(),
            client_id: cx.new(|cx| TextField::new(cx).label("Client ID").placeholder("Tu client ID de Spotify")),
            tidal_client_id: cx.new(|cx| TextField::new(cx).label("Client ID").placeholder("Tu client ID de Tidal")),
            tidal_paste: cx.new(|cx| {
                TextField::new(cx).label("Dirección de redirección").placeholder("Pega aquí la dirección final")
            }),
            status: HashMap::new(),
            scans: HashMap::new(),
            reports: HashMap::new(),
            watchers: HashMap::new(),
            loading: false,
            removing: None,
            replay_gain: settings::replay_gain(),
            form,
            external: Vec::new(),
            external_loading: false,
            consent: None,
            consent_ack: false,
            consent_busy: false,
            external_auth: None,
            installing: false,
            install_error: None,
            uninstalling: None,
            sandbox_off: settings::sandbox_off(),
            auth_secret: cx.new(|cx| TextField::new(cx).label("Valor").placeholder("Escríbelo aquí").secret(true)),
            auth_plain: cx.new(|cx| TextField::new(cx).label("Valor").placeholder("Escríbelo aquí")),
            logs: None,
            logs_loading: false,
            logs_field: cx.new(|cx| {
                TextArea::new(cx).placeholder("Sin registros.").min_rows(10).max_height(px(320.))
            }),
            external_busy: None,
            status_generation: 0,
            scan_generation: 0,
            external_generation: 0,
        }
    }

    fn local_library(&self, id: &str) -> Option<Arc<LocalLibrary>> {
        self.built.get(id).and_then(|built| built.local.clone())
    }

    /// The handles of a source that is already built (its provider and, by kind, the handle to
    /// report playback to it), if it is in the hub's plans.
    pub fn built(&self, id: &str) -> Option<&Built> {
        self.built.get(id)
    }

    fn config(&self, id: &str) -> Option<&SourceConfig> {
        self.configs.iter().find(|config| config.id == id)
    }

    /// The first local library the user has, if any.
    fn first_local(&self) -> Option<&SourceConfig> {
        self.configs.iter().find(|config| config.kind() == KIND_LOCAL)
    }

    fn ids(&self) -> Vec<String> {
        let mut ids = vec![YTM_ID.to_string(), IMPORTED_ID.to_string()];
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

/// What the Jellyfin server said about itself, for the green line under the form.
pub fn jellyfin_server_text(info: &play_jellyfin::ServerInfo) -> String {
    match (info.name.trim().is_empty(), &info.version) {
        (true, _) => "Conectado al servidor".to_string(),
        (false, Some(version)) => format!("Conectado a {} {version}", info.name.trim()),
        (false, None) => format!("Conectado a {}", info.name.trim()),
    }
}

/// What an import of the read-only provider brought, as a sentence; `None` when empty.
pub(crate) fn imported_summary_of(provider: &play_import::ImportedProvider) -> Option<String> {
    let (playlists, tracks, without_isrc, metadata_only) = listen::summarize_library(&provider.snapshot());
    if playlists == 0 && tracks == 0 {
        return None;
    }
    Some(listen::import_summary(playlists, tracks, without_isrc, metadata_only))
}

/// Seconds since the epoch, for the secret blobs that remember when a token stops working.
fn unix_secs(time: std::time::SystemTime) -> i64 {
    time.duration_since(std::time::UNIX_EPOCH).map(|ago| ago.as_secs() as i64).unwrap_or(0)
}

fn system_time(secs: i64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs.max(0) as u64)
}

/// The login and the download, on a background thread: waits for the browser redirect, trades
/// the code for tokens, saves the login to the keyring and downloads the library. Secrets travel
/// from the field to the keyring inside this thread and never reach a log or an error.
fn spotify_login_job(
    client_id: &str,
    enrich: bool,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    let failed = |error: play_import::ImportError| {
        let _ = sender.send(ImportMessage::Failed(error.to_string()));
    };
    let verifier = match play_import::generate_verifier() {
        Ok(verifier) => verifier,
        Err(error) => return failed(error),
    };
    let state = match play_import::generate_state() {
        Ok(state) => state,
        Err(error) => return failed(error),
    };
    let url = match play_import::authorize_url(
        client_id,
        SPOTIFY_PORT,
        &state,
        &play_import::challenge_s256(&verifier),
    ) {
        Ok(url) => url,
        Err(error) => return failed(error),
    };
    let _ = sender.send(ImportMessage::AuthUrl(url));
    let code = match play_import::wait_for_code(SPOTIFY_PORT, &state, play_import::DEFAULT_TIMEOUT, cancel) {
        Ok(code) => code,
        Err(error) => {
            if error == play_import::ImportError::Timeout {
                let _ = sender.send(ImportMessage::Failed(format!(
                    "{error}; pulsa «Conectar con Spotify» de nuevo"
                )));
            } else {
                failed(error);
            }
            return;
        }
    };
    let tokens = match play_import::exchange_code(play_import::TOKEN_URL, client_id, &code, &verifier, SPOTIFY_PORT) {
        Ok(tokens) => tokens,
        Err(error) => return failed(error),
    };
    let secret = listen::SpotifySecret {
        client_id: client_id.to_string(),
        access_token: tokens.access_token().to_string(),
        refresh_token: tokens.refresh_token().unwrap_or_default().to_string(),
        expires_at: unix_secs(tokens.expires_at),
    };
    if let Err(err) = play_account::save_provider_secret("spotify", &secret.encode()) {
        log::warn!("spotify: the secret could not be saved ({err:#})");
        let _ = sender.send(ImportMessage::Failed("No se pudo guardar la sesión en el llavero".to_string()));
        return;
    }
    spotify_download_job(&secret, enrich, cancel, sender);
}

/// Imports again with the login that is saved, refreshing the token when it ran dry.
fn spotify_reimport_job(
    enrich: bool,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    let raw = match play_account::load_provider_secret("spotify") {
        Ok(Some(secret)) => secret.expose().to_string(),
        _ => {
            let _ = sender.send(ImportMessage::Failed("Falta iniciar sesión con Spotify".to_string()));
            return;
        }
    };
    let Some(secret) = listen::SpotifySecret::decode(&raw) else {
        let _ = sender.send(ImportMessage::Failed("La sesión guardada no sirve; conecta de nuevo".to_string()));
        return;
    };
    spotify_download_job(&secret, enrich, cancel, sender);
}

/// Downloads the library with the login, refreshing the token when it ran dry, then saves it.
fn spotify_download_job(
    secret: &listen::SpotifySecret,
    enrich: bool,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    let failed = |error: play_import::ImportError| {
        let _ = sender.send(ImportMessage::Failed(error.to_string()));
    };
    let mut secret = secret.clone();
    let tokens = play_import::Tokens::new(
        secret.access_token.clone(),
        (!secret.refresh_token.trim().is_empty()).then(|| secret.refresh_token.clone()),
        system_time(secret.expires_at),
    );
    if tokens.needs_refresh() {
        match play_import::refresh_tokens(play_import::TOKEN_URL, &secret.client_id, &secret.refresh_token) {
            Ok(fresh) => {
                secret.access_token = fresh.access_token().to_string();
                if let Some(rotated) = fresh.refresh_token() {
                    secret.refresh_token = rotated.to_string();
                }
                secret.expires_at = unix_secs(fresh.expires_at);
                if let Err(err) = play_account::save_provider_secret("spotify", &secret.encode()) {
                    log::warn!("spotify: the refreshed secret could not be saved ({err:#})");
                }
            }
            Err(error) => return failed(error),
        }
    }
    let client = play_import::SpotifyClient::new(&secret.access_token);
    let progress = |progress: play_import::Progress| {
        let busy = if progress.stage == play_import::spotify::stage::ITEMS {
            ImportBusy::Importing { done: progress.done, total: progress.total.unwrap_or(0) }
        } else {
            ImportBusy::Importing { done: 0, total: 0 }
        };
        let _ = sender.send(ImportMessage::Progress(busy));
    };
    let mut library = match client.import(cancel, &progress) {
        Ok(library) => library,
        Err(error) => return failed(error),
    };
    finish_job(&mut library, enrich, cancel, sender);
}

/// The login and the download of Tidal, on a background thread: waits for the browser redirect
/// (or a pasted address), trades the code for tokens, saves the login to the keyring and
/// downloads the library. Secrets travel from the field to the keyring inside this thread and
/// never reach a log or an error.
fn tidal_login_job(
    client_id: &str,
    state: &str,
    verifier: &str,
    enrich: bool,
    cancel: &AtomicBool,
    pasted: &Arc<Mutex<Option<String>>>,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    let failed = |error: play_import::ImportError| {
        let _ = sender.send(ImportMessage::Failed(error.to_string()));
    };
    let url = match play_tidal::authorize_url(client_id, TIDAL_PORT, state, &play_tidal::challenge_s256(verifier)) {
        Ok(url) => url,
        Err(error) => return failed(error),
    };
    let _ = sender.send(ImportMessage::AuthUrl(url));
    let code = match wait_for_tidal_code(state, cancel, pasted) {
        Ok(code) => code,
        Err(error) => {
            if error == play_import::ImportError::Timeout {
                let _ = sender.send(ImportMessage::Failed(format!(
                    "{error}; pulsa «Conectar con Tidal» de nuevo"
                )));
            } else {
                failed(error);
            }
            return;
        }
    };
    let tokens = match play_tidal::exchange_code(client_id, &code, verifier, TIDAL_PORT) {
        Ok(tokens) => tokens,
        Err(error) => return failed(error),
    };
    let secret = listen::TidalSecret {
        client_id: client_id.to_string(),
        access_token: tokens.access_token().to_string(),
        refresh_token: tokens.refresh_token().unwrap_or_default().to_string(),
        expires_at: unix_secs(tokens.expires_at),
    };
    if let Err(err) = play_account::save_provider_secret("tidal", &secret.encode()) {
        log::warn!("tidal: the secret could not be saved ({err:#})");
        let _ = sender.send(ImportMessage::Failed("No se pudo guardar la sesión en el llavero".to_string()));
        return;
    }
    tidal_download_job(&secret, enrich, cancel, sender);
}

/// Waits for the Tidal authorization code: the loopback listener when it binds, a pasted address
/// otherwise (the port may be busy or the browser may run elsewhere). Bounded by the same
/// timeout and the same cancellation either way; a code pasted at the last moment still counts.
fn wait_for_tidal_code(
    state: &str,
    cancel: &AtomicBool,
    pasted: &Arc<Mutex<Option<String>>>,
) -> Result<String, play_import::ImportError> {
    let take_pasted = || pasted.lock().ok().and_then(|mut slot| slot.take());
    let listener = std::net::TcpListener::bind(format!("127.0.0.1:{TIDAL_PORT}")).ok();
    match listener {
        Some(listener) => match play_tidal::wait_for_code_on(&listener, state, play_tidal::DEFAULT_TIMEOUT, cancel) {
            Ok(code) => Ok(code),
            Err(error) => take_pasted().map(Ok).unwrap_or(Err(error)),
        },
        None => paste_wait_loop(cancel, pasted),
    }
}

/// Waits for a pasted redirect address when the loopback listener could not bind. Same timeout
/// and same cancellation as the listener; never blocks the window.
fn paste_wait_loop(
    cancel: &AtomicBool,
    pasted: &Arc<Mutex<Option<String>>>,
) -> Result<String, play_import::ImportError> {
    let deadline = std::time::Instant::now() + play_tidal::DEFAULT_TIMEOUT;
    loop {
        if let Some(code) = pasted.lock().ok().and_then(|mut slot| slot.take()) {
            return Ok(code);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(play_import::ImportError::Cancelled);
        }
        if std::time::Instant::now() >= deadline {
            return Err(play_import::ImportError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Imports again with the Tidal login that is saved, refreshing the token when it ran dry.
fn tidal_reimport_job(
    enrich: bool,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    let raw = match play_account::load_provider_secret("tidal") {
        Ok(Some(secret)) => secret.expose().to_string(),
        _ => {
            let _ = sender.send(ImportMessage::Failed("Falta iniciar sesión con Tidal".to_string()));
            return;
        }
    };
    let Some(secret) = listen::TidalSecret::decode(&raw) else {
        let _ = sender.send(ImportMessage::Failed("La sesión guardada no sirve; conecta de nuevo".to_string()));
        return;
    };
    tidal_download_job(&secret, enrich, cancel, sender);
}

/// Downloads the Tidal library with the login, refreshing the token when it ran dry, then saves it.
fn tidal_download_job(
    secret: &listen::TidalSecret,
    enrich: bool,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    let failed = |error: play_import::ImportError| {
        let _ = sender.send(ImportMessage::Failed(error.to_string()));
    };
    let mut secret = secret.clone();
    let tokens = play_import::Tokens::new(
        secret.access_token.clone(),
        (!secret.refresh_token.trim().is_empty()).then(|| secret.refresh_token.clone()),
        system_time(secret.expires_at),
    );
    if tokens.needs_refresh() {
        match play_tidal::refresh_tokens(&secret.client_id, &secret.refresh_token) {
            Ok(fresh) => {
                secret.access_token = fresh.access_token().to_string();
                if let Some(rotated) = fresh.refresh_token() {
                    secret.refresh_token = rotated.to_string();
                }
                secret.expires_at = unix_secs(fresh.expires_at);
                if let Err(err) = play_account::save_provider_secret("tidal", &secret.encode()) {
                    log::warn!("tidal: the refreshed secret could not be saved ({err:#})");
                }
            }
            Err(error) => return failed(error),
        }
    }
    let client = play_tidal::TidalClient::new(&secret.access_token);
    let progress = |progress: play_tidal::Progress| {
        let busy = if progress.stage == play_tidal::client::stage::ITEMS {
            ImportBusy::Importing { done: progress.done, total: progress.total.unwrap_or(0) }
        } else {
            ImportBusy::Importing { done: 0, total: 0 }
        };
        let _ = sender.send(ImportMessage::Progress(busy));
    };
    let mut library = match play_tidal::import_library(&client, &progress, cancel) {
        Ok(library) => library,
        Err(error) => return failed(error),
    };
    finish_job(&mut library, enrich, cancel, sender);
}

/// Imports the unzipped "Download your data" package of Spotify. The caller unzipped first: the
/// `zip` format is not a dependency, so the folder is read as it is.
fn spotify_folder_job(
    dir: &std::path::Path,
    enrich: bool,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    match play_import::takeout::import_dir(dir) {
        Ok(mut library) => finish_job(&mut library, enrich, cancel, sender),
        Err(error) => {
            let _ = sender.send(ImportMessage::Failed(error.to_string()));
        }
    }
}

/// Runs the shared enrichment and save, answering `Done` or `Failed` for the sheet.
fn finish_job(
    library: &mut play_import::ImportedLibrary,
    enrich: bool,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<ImportMessage>,
) {
    let report = |done: usize, total: usize| {
        let _ = sender.send(ImportMessage::Progress(ImportBusy::Enriching { done, total }));
    };
    match finish_imported_library(library, enrich, cancel, &report) {
        Ok(summary) => {
            let _ = sender.send(ImportMessage::Done(summary));
        }
        Err(message) => {
            let _ = sender.send(ImportMessage::Failed(message));
        }
    }
}

/// Completes the ISRCs the saved library still misses, on a background thread. Both services
/// share the file, so this works for either of them.
fn enrich_job(cancel: &AtomicBool, sender: &std::sync::mpsc::Sender<ImportMessage>) {
    let report = |done: usize, total: usize| {
        let _ = sender.send(ImportMessage::Progress(ImportBusy::Enriching { done, total }));
    };
    let dir = settings::scrobble_dir();
    let mut library = match play_import::load(&dir) {
        Ok(library) => library,
        Err(error) => {
            let _ = sender.send(ImportMessage::Failed(error.to_string()));
            return;
        }
    };
    if let Err(message) = enrich_missing_isrc(&mut library, cancel, &report) {
        let _ = sender.send(ImportMessage::Failed(message));
        return;
    }
    match store_imported(&library) {
        Ok(summary) => {
            let _ = sender.send(ImportMessage::Done(summary));
        }
        Err(message) => {
            let _ = sender.send(ImportMessage::Failed(message));
        }
    }
}

/// Enriches the library when asked and saves it, answering the summary sentence for the sheet.
/// Shared by the Spotify and Tidal downloads: both write the same "Importadas" file.
fn finish_imported_library(
    library: &mut play_import::ImportedLibrary,
    enrich: bool,
    cancel: &AtomicBool,
    report: &dyn Fn(usize, usize),
) -> Result<String, String> {
    if enrich {
        enrich_missing_isrc(library, cancel, report)?;
    }
    store_imported(library)
}

/// Saves the library and answers the summary sentence for the sheet.
fn store_imported(library: &play_import::ImportedLibrary) -> Result<String, String> {
    play_import::save(&settings::scrobble_dir(), library).map_err(|error| error.to_string())?;
    let (playlists, tracks, without_isrc, metadata_only) = listen::summarize_library(library);
    Ok(listen::import_summary(playlists, tracks, without_isrc, metadata_only))
}

/// Completes the ISRCs of the songs that miss one, with MusicBrainz, at most one request per
/// second. Best effort per song; cancelling stops the walk. `report` gets `(done, total)`.
fn enrich_missing_isrc(
    library: &mut play_import::ImportedLibrary,
    cancel: &AtomicBool,
    report: &dyn Fn(usize, usize),
) -> Result<(), String> {
    fn missing(track: &play_import::ImportedTrack) -> bool {
        track.isrc.as_deref().is_none_or(|isrc| isrc.trim().is_empty())
    }
    let total = library.liked.iter().filter(|track| missing(track)).count()
        + library.playlists.iter().flat_map(|playlist| playlist.tracks.iter()).filter(|track| missing(track)).count();
    if total == 0 {
        return Ok(());
    }
    let client = play_import::MusicBrainzClient::new(format!("atic-play/{}", env!("CARGO_PKG_VERSION")))
        .map_err(|error| error.to_string())?;
    let mut done = 0;
    let mut enrich = |track: &mut play_import::ImportedTrack| {
        if cancel.load(Ordering::Relaxed) {
            return Err("La importación se canceló".to_string());
        }
        if missing(track) {
            *track = client.complete_track(track);
            done += 1;
            report(done, total);
        }
        Ok(())
    };
    for track in &mut library.liked {
        enrich(track)?;
    }
    for playlist in &mut library.playlists {
        for track in &mut playlist.tracks {
            enrich(track)?;
        }
    }
    Ok(())
}

/// How the adapter would run right now, for the consent dialog: confined or not.
fn sandbox_consent_text() -> String {
    if !sandbox_available() {
        return "no disponible en este sistema".to_string();
    }
    match providers::external_host().sandbox_mode() {
        SandboxMode::Auto => {
            "activado (restringido: sin red salvo los hosts declarados, sin tu llavero ni tus archivos, solo escribe en su carpeta de datos)".to_string()
        }
        SandboxMode::Off => "desactivado: el adaptador podrá leer tus archivos".to_string(),
    }
}

/// What a failed external-adapter call says, in words that say what to do. It never carries
/// technical details (paths, hashes, urls).
pub fn external_error_text(error: &play_external::ExternalError) -> String {    match error {
        play_external::ExternalError::ConsentRequired => {
            "Falta aprobar este adaptador antes de usarlo.".to_string()
        }
        play_external::ExternalError::HashChanged => {
            "El programa del adaptador cambió. Revísalo y apruébalo de nuevo.".to_string()
        }
        play_external::ExternalError::Incompatible => {
            "El adaptador habla otra versión del protocolo. Actualízalo.".to_string()
        }
        play_external::ExternalError::Disabled => {
            "El adaptador se cayó varias veces y quedó desactivado. Reactívalo.".to_string()
        }
        play_external::ExternalError::Invalid(_) => "El adaptador no es válido.".to_string(),
        play_external::ExternalError::Unavailable(_) => "El adaptador no está disponible.".to_string(),
        play_external::ExternalError::Network(_) => {
            "Problema de conexión con el adaptador. Vuelve a intentarlo.".to_string()
        }
        play_external::ExternalError::Cancelled => "Se canceló la petición.".to_string(),
        play_external::ExternalError::Adapter(error) => format!("{error}."),
    }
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
        self.sources.tab = SourcesTab::Sources;
        self.sources.removing = None;
        self.sources.spotify.confirm_disconnect = false;
        self.sources.tidal.confirm_disconnect = false;
        self.refresh_spotify(cx);
        self.refresh_tidal(cx);
        self.refresh_source_status(cx);
        self.refresh_external(cx);
        cx.notify();
    }

    pub fn close_sources(&mut self, cx: &mut Context<Self>) {
        self.sources.open = false;
        self.sources.screen = Screen::List;
        self.sources.tab = SourcesTab::Sources;
        self.sources.removing = None;
        self.sources.consent = None;
        self.sources.consent_ack = false;
        self.sources.external_auth = None;
        self.sources.logs = None;
        self.sources.install_error = None;
        self.sources.uninstalling = None;
        // The dialog may close mid-import: the work stops cleanly instead of running unseen.
        self.cancel_spotify();
        self.cancel_tidal();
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
    pub(crate) fn rebuild_hub(&mut self, cx: &mut Context<Self>) {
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
        // The user's own imports, when they are on: they never play, so they stand last and the
        // resolver matches their songs with the sources above.
        if sources::is_enabled(&self.prefs, IMPORTED_ID)
            && let Some(imported) = self.sources.imported.clone()
        {
            list.push(imported as Arc<dyn play_provider::Provider>);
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
        // The streams resolve again from the new hub: the pending preload is gone.
        self.drop_preload(crate::playback::Invalidate::SourceChanged);
        self.schedule_preload(cx);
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
        // "Importadas" is built in, not configured: only its switch and its place live in the prefs.
        let kind = if id == IMPORTED_ID {
            KIND_IMPORTED
        } else {
            let Some(kind) = self.sources.config(id).map(|config| config.kind()) else {
                return;
            };
            kind
        };
        self.update_prefs(|prefs| sources::set_enabled(prefs, id, kind, enabled), cx);
        if kind == KIND_EXTERNAL {
            // Taking an adapter out of the hub stops its process; putting it back starts it
            // again on a background thread, but only with a vigente consent.
            if enabled {
                self.rebuild_external(id, cx);
            } else {
                providers::external_host().deactivate(id);
                self.rebuild_hub(cx);
                self.refresh_external(cx);
            }
            self.refresh_source_status(cx);
            return;
        }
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
        // "Importadas" has no settings entry: removing it only deletes the library it holds. The
        // Spotify login stays, so importing again does not ask the browser.
        if id == IMPORTED_ID {
            self.forget_imported(cx);
            return;
        }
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
        if config.kind() == KIND_EXTERNAL {
            providers::external_host().deactivate(id);
            self.refresh_external(cx);
        }
        let name = config.name.clone();
        let id = id.to_string();
        // The secret and the index are ours to delete: the music files are never touched. An
        // external adapter keeps its own tokens in its data dir: they stay for a reinstall.
        cx.background_spawn(async move {
            if (config.kind() == KIND_SUBSONIC || config.kind() == KIND_JELLYFIN)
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

    // ------------------------------------------------------------ the imported library

    /// Loads `imported.json` on a background thread and registers it in the hub. A missing file
    /// is an empty library; the sheet shows the row as soon as there is something in it.
    pub fn load_imported(&mut self, cx: &mut Context<Self>) {
        let dir = settings::scrobble_dir();
        cx.spawn(async move |this, cx| {
            let (provider, summary, spotify, tidal) = cx
                .background_spawn(async move {
                    let provider = providers::build_imported(&dir);
                    let summary = imported_summary_of(&provider);
                    let spotify = play_account::load_provider_secret("spotify")
                        .ok()
                        .flatten()
                        .and_then(|secret| listen::SpotifySecret::decode(secret.expose()))
                        .is_some();
                    let tidal = play_account::load_provider_secret("tidal")
                        .ok()
                        .flatten()
                        .and_then(|secret| listen::TidalSecret::decode(secret.expose()))
                        .is_some();
                    (provider, summary, spotify, tidal)
                })
                .await;
            this.update(cx, |model, cx| {
                model.sources.imported = Some(provider);
                model.sources.imported_summary = summary;
                if model.sources.spotify.busy.is_none() {
                    model.sources.spotify.connected = spotify;
                }
                if model.sources.tidal.busy.is_none() {
                    model.sources.tidal.connected = tidal;
                }
                model.rebuild_hub(cx);
                model.refresh_source_status(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Asks the keyring whether an own-library login is saved. Called when the sheet opens, away
    /// from the window; the import threads set the flag themselves when they finish.
    fn refresh_import(&mut self, service: ImportService, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let connected = cx
                .background_spawn(async move {
                    let raw = play_account::load_provider_secret(service.secret_key())
                        .ok()
                        .flatten()
                        .map(|secret| secret.expose().to_string());
                    match (service, raw) {
                        (ImportService::Spotify, Some(raw)) => listen::SpotifySecret::decode(&raw).is_some(),
                        (ImportService::Tidal, Some(raw)) => listen::TidalSecret::decode(&raw).is_some(),
                        _ => false,
                    }
                })
                .await;
            this.update(cx, |model, cx| {
                // A running thread owns the flag while it works.
                let ui = service.ui(&mut model.sources);
                if ui.busy.is_none() {
                    ui.connected = connected;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Asks the keyring whether a Spotify login is saved. Called when the sheet opens, away from
    /// the window; the import threads set the flag themselves when they finish.
    pub fn refresh_spotify(&mut self, cx: &mut Context<Self>) {
        self.refresh_import(ImportService::Spotify, cx);
    }

    /// Asks the keyring whether a Tidal login is saved. Called when the sheet opens, away from
    /// the window; the import threads set the flag themselves when they finish.
    pub fn refresh_tidal(&mut self, cx: &mut Context<Self>) {
        self.refresh_import(ImportService::Tidal, cx);
    }

    // ------------------------------------------------------------ spotify import

    /// Starts the Spotify login: the sheet shows the link, and the browser opens only when the
    /// user asks for it. Everything (redirect, tokens, download) runs on a background thread.
    pub fn start_spotify_connect(&mut self, cx: &mut Context<Self>) {
        if self.sources.spotify.busy.is_some() {
            return;
        }
        let typed = self.sources.client_id.read(cx).text().to_string();
        let client_id = match listen::validate_client_id(&typed) {
            Ok(id) => id,
            Err(message) => {
                self.sources.spotify.error = Some(message.to_string());
                cx.notify();
                return;
            }
        };
        self.sources.spotify.error = None;
        self.sources.spotify.auth_url = None;
        self.sources.spotify.summary = None;
        self.sources.spotify.confirm_disconnect = false;
        self.sources.spotify.busy = Some(ImportBusy::Connecting);
        let cancel = Arc::new(AtomicBool::new(false));
        self.sources.spotify.cancel = Some(cancel.clone());
        let enrich = self.sources.spotify.enrich;
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("spotify-connect".to_string())
            .spawn(move || spotify_login_job(&client_id, enrich, &cancel, &sender))
            .ok();
        self.sources.spotify.job += 1;
        let job = self.sources.spotify.job;
        self.poll_import(ImportService::Spotify, messages, job, cx);
        cx.notify();
    }

    /// Imports again with the login that is saved, without asking the browser.
    pub fn import_spotify_again(&mut self, cx: &mut Context<Self>) {
        if self.sources.spotify.busy.is_some() {
            return;
        }
        self.sources.spotify.error = None;
        self.sources.spotify.summary = None;
        self.sources.spotify.confirm_disconnect = false;
        self.sources.spotify.busy = Some(ImportBusy::Importing { done: 0, total: 0 });
        let cancel = Arc::new(AtomicBool::new(false));
        self.sources.spotify.cancel = Some(cancel.clone());
        let enrich = self.sources.spotify.enrich;
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("spotify-import".to_string())
            .spawn(move || spotify_reimport_job(enrich, &cancel, &sender))
            .ok();
        self.sources.spotify.job += 1;
        let job = self.sources.spotify.job;
        self.poll_import(ImportService::Spotify, messages, job, cx);
        cx.notify();
    }

    /// Starts the Tidal login: the sheet shows the link, and the browser opens only when the
    /// user asks for it. Everything (redirect, tokens, download) runs on a background thread.
    /// When the loopback listener misses the redirect, a pasted address counts instead.
    pub fn start_tidal_connect(&mut self, cx: &mut Context<Self>) {
        if self.sources.tidal.busy.is_some() {
            return;
        }
        let typed = self.sources.tidal_client_id.read(cx).text().to_string();
        let client_id = match listen::validate_tidal_client_id(&typed) {
            Ok(id) => id,
            Err(message) => {
                self.sources.tidal.error = Some(message.to_string());
                cx.notify();
                return;
            }
        };
        let (verifier, state) = match (play_tidal::generate_verifier(), play_tidal::generate_state()) {
            (Ok(verifier), Ok(state)) => (verifier, state),
            _ => {
                self.sources.tidal.error = Some("No se pudo iniciar la conexión".to_string());
                cx.notify();
                return;
            }
        };
        self.sources.tidal.error = None;
        self.sources.tidal.auth_url = None;
        self.sources.tidal.summary = None;
        self.sources.tidal.confirm_disconnect = false;
        self.sources.tidal.pending_state = Some(state.clone());
        self.sources.tidal.busy = Some(ImportBusy::Connecting);
        let cancel = Arc::new(AtomicBool::new(false));
        self.sources.tidal.cancel = Some(cancel.clone());
        let pasted = Arc::new(Mutex::new(None));
        self.sources.tidal.pasted = Some(pasted.clone());
        self.sources.tidal_paste.update(cx, |field, cx| field.set_text("", cx));
        let enrich = self.sources.tidal.enrich;
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("tidal-connect".to_string())
            .spawn(move || tidal_login_job(&client_id, &state, &verifier, enrich, &cancel, &pasted, &sender))
            .ok();
        self.sources.tidal.job += 1;
        let job = self.sources.tidal.job;
        self.poll_import(ImportService::Tidal, messages, job, cx);
        cx.notify();
    }

    /// Imports again with the Tidal login that is saved, without asking the browser.
    pub fn import_tidal_again(&mut self, cx: &mut Context<Self>) {
        if self.sources.tidal.busy.is_some() {
            return;
        }
        self.sources.tidal.error = None;
        self.sources.tidal.summary = None;
        self.sources.tidal.confirm_disconnect = false;
        self.sources.tidal.busy = Some(ImportBusy::Importing { done: 0, total: 0 });
        let cancel = Arc::new(AtomicBool::new(false));
        self.sources.tidal.cancel = Some(cancel.clone());
        let enrich = self.sources.tidal.enrich;
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("tidal-import".to_string())
            .spawn(move || tidal_reimport_job(enrich, &cancel, &sender))
            .ok();
        self.sources.tidal.job += 1;
        let job = self.sources.tidal.job;
        self.poll_import(ImportService::Tidal, messages, job, cx);
        cx.notify();
    }

    /// Uses the redirect address the user pasted for the running Tidal login: a bad address
    /// answers right away in the sheet, a good one goes to the waiting thread.
    pub fn use_pasted_tidal_url(&mut self, cx: &mut Context<Self>) {
        let Some(expected) = self.sources.tidal.pending_state.clone() else {
            self.sources.tidal.error = Some("Conecta con Tidal primero".to_string());
            cx.notify();
            return;
        };
        let pasted = self.sources.tidal_paste.read(cx).text().to_string();
        match sources::tidal_code_from_pasted(&pasted, &expected) {
            Err(message) => {
                self.sources.tidal.error = Some(message.to_string());
                cx.notify();
            }
            Ok(code) => {
                if let Some(slot) = self.sources.tidal.pasted.clone() {
                    slot.lock().ok().and_then(|mut slot| slot.replace(code));
                }
                self.sources.tidal_paste.update(cx, |field, cx| field.set_text("", cx));
                self.cancel_tidal();
                cx.notify();
            }
        }
    }

    /// Opens the folder picker for the unzipped "Download your data" package of Spotify.
    pub fn pick_spotify_folder(&mut self, cx: &mut Context<Self>) {
        if self.sources.spotify.busy.is_some() {
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Elige la carpeta descomprimida de Spotify".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            this.update(cx, |model, cx| model.import_spotify_folder(paths.into_iter().next(), cx))
                .ok();
        })
        .detach();
    }

    fn import_spotify_folder(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(dir) = dir else {
            return;
        };
        self.sources.spotify.error = None;
        self.sources.spotify.summary = None;
        self.sources.spotify.confirm_disconnect = false;
        self.sources.spotify.busy = Some(ImportBusy::Importing { done: 0, total: 0 });
        let cancel = Arc::new(AtomicBool::new(false));
        self.sources.spotify.cancel = Some(cancel.clone());
        let enrich = self.sources.spotify.enrich;
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("spotify-takeout".to_string())
            .spawn(move || spotify_folder_job(&dir, enrich, &cancel, &sender))
            .ok();
        self.sources.spotify.job += 1;
        let job = self.sources.spotify.job;
        self.poll_import(ImportService::Spotify, messages, job, cx);
        cx.notify();
    }

    // ------------------------------------------------------------ tidal import

    /// Completes the ISRCs the library still misses, with MusicBrainz (at most one request per
    /// second), on a background thread with progress and cancellation.
    pub fn enrich_imported(&mut self, service: ImportService, cx: &mut Context<Self>) {
        if service.ui(&mut self.sources).busy.is_some() {
            return;
        }
        if self.sources.imported_summary.is_none() {
            service.ui(&mut self.sources).error = Some("Importa primero tu biblioteca".to_string());
            cx.notify();
            return;
        }
        let ui = service.ui(&mut self.sources);
        ui.error = None;
        ui.busy = Some(ImportBusy::Enriching { done: 0, total: 0 });
        let cancel = Arc::new(AtomicBool::new(false));
        ui.cancel = Some(cancel.clone());
        let (sender, messages) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name(format!("{}-enrich", service.secret_key()))
            .spawn(move || enrich_job(&cancel, &sender))
            .ok();
        let ui = service.ui(&mut self.sources);
        ui.job += 1;
        let job = ui.job;
        self.poll_import(service, messages, job, cx);
        cx.notify();
    }

    /// Stops the running login, download or enrichment of one service. The thread answers as cancelled.
    fn cancel_import(&mut self, service: ImportService) {
        if let Some(cancel) = service.ui(&mut self.sources).cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Stops the running Spotify login, download or enrichment. The thread answers as cancelled.
    pub fn cancel_spotify(&mut self) {
        self.cancel_import(ImportService::Spotify);
    }

    /// Stops the running Tidal login, download or enrichment. The thread answers as cancelled.
    pub fn cancel_tidal(&mut self) {
        self.cancel_import(ImportService::Tidal);
    }

    /// Forgets one service login (keyring and client id) and the imported library. The first
    /// click arms the button, the second removes everything. Both services share the same
    /// "Importadas" file, so disconnecting either one clears it.
    pub fn disconnect_import(&mut self, service: ImportService, cx: &mut Context<Self>) {
        let ui = service.ui(&mut self.sources);
        if ui.busy.is_some() {
            return;
        }
        if !ui.confirm_disconnect {
            ui.confirm_disconnect = true;
            cx.notify();
            return;
        }
        ui.confirm_disconnect = false;
        self.cancel_import(service);
        let key = service.secret_key();
        let name = service.name();
        let dir = settings::scrobble_dir();
        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move {
                if let Err(err) = play_account::delete_provider_secret(key) {
                    log::warn!("{key}: the secret could not be deleted ({err:#})");
                }
                if let Err(err) = play_import::forget_all(&dir) {
                    log::warn!("{key}: the library could not be deleted ({err})");
                }
            })
            .await;
            this.update(cx, |model, cx| {
                if let Some(imported) = model.sources.imported.clone() {
                    imported.forget();
                }
                model.sources.imported_summary = None;
                let ui = service.ui(&mut model.sources);
                ui.connected = false;
                ui.summary = None;
                ui.error = None;
                ui.auth_url = None;
                ui.pending_state = None;
                ui.pasted = None;
                model.update_prefs(|prefs| sources::forget(prefs, IMPORTED_ID), cx);
                model.rebuild_hub(cx);
                model.refresh_source_status(cx);
                model.library_sources_changed(cx);
                model.say(format!("Desconectaste {name} y borraste lo importado"), cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Forgets the Spotify login (keyring and client id) and the imported library. The first
    /// click arms the button, the second removes everything.
    pub fn disconnect_spotify(&mut self, cx: &mut Context<Self>) {
        self.disconnect_import(ImportService::Spotify, cx);
    }

    /// Forgets the Tidal login (keyring and client id) and the imported library. The first
    /// click arms the button, the second removes everything.
    pub fn disconnect_tidal(&mut self, cx: &mut Context<Self>) {
        self.disconnect_import(ImportService::Tidal, cx);
    }

    /// Picks up the progress of an import thread until it answers. Closing the sheet cancels the
    /// work; the loop then only puts the thread to rest.
    fn poll_import(
        &mut self,
        service: ImportService,
        messages: std::sync::mpsc::Receiver<ImportMessage>,
        job: u64,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(IMPORT_POLL).await;
                let running = this.update(cx, |model, cx| {
                    let ui = service.ui(&mut model.sources);
                    if ui.busy.is_none() || ui.job != job {
                        return false;
                    }
                    let mut finished = false;
                    loop {
                        match messages.try_recv() {
                            Ok(ImportMessage::AuthUrl(url)) => {
                                service.ui(&mut model.sources).auth_url = Some(url);
                            }
                            Ok(ImportMessage::Progress(busy)) => {
                                service.ui(&mut model.sources).busy = Some(busy);
                            }
                            Ok(ImportMessage::Done(summary)) => {
                                model.import_done(service, summary, job, cx);
                                finished = true;
                                break;
                            }
                            Ok(ImportMessage::Failed(error)) => {
                                let ui = service.ui(&mut model.sources);
                                ui.busy = None;
                                ui.auth_url = None;
                                ui.cancel = None;
                                ui.pending_state = None;
                                ui.pasted = None;
                                ui.error = Some(error);
                                finished = true;
                                break;
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => break,
                            // The thread died without answering: stop waiting instead of polling
                            // forever.
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                let ui = service.ui(&mut model.sources);
                                ui.busy = None;
                                ui.auth_url = None;
                                ui.cancel = None;
                                ui.pending_state = None;
                                ui.pasted = None;
                                ui.error = Some("La importación se interrumpió".to_string());
                                finished = true;
                                break;
                            }
                        }
                    }
                    cx.notify();
                    !finished
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// The import thread answered: reload the provider from disk and show it. The file read runs
    /// away from the window; only then does the hub and the library learn about the import.
    fn import_done(&mut self, service: ImportService, summary: String, job: u64, cx: &mut Context<Self>) {
        let ui = service.ui(&mut self.sources);
        ui.busy = None;
        ui.auth_url = None;
        ui.cancel = None;
        ui.pending_state = None;
        ui.pasted = None;
        ui.error = None;
        ui.connected = true;
        ui.summary = Some(summary.clone());
        let name = service.name();
        cx.spawn(async move |this, cx| {
            let dir = settings::scrobble_dir();
            let (provider, summary) = cx
                .background_spawn(async move {
                    let provider = providers::build_imported(&dir);
                    let summary = imported_summary_of(&provider).unwrap_or(summary);
                    (provider, summary)
                })
                .await;
            this.update(cx, |model, cx| {
                if service.ui(&mut model.sources).job != job {
                    return;
                }
                model.sources.imported = Some(provider);
                model.sources.imported_summary = Some(summary);
                model.rebuild_hub(cx);
                model.refresh_source_status(cx);
                model.library_sources_changed(cx);
                model.say(format!("Listo: tu biblioteca de {name} ya está en Importadas"), cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Deletes the imported library (file and memory) but keeps the Spotify login.
    pub fn forget_imported(&mut self, cx: &mut Context<Self>) {
        let dir = settings::scrobble_dir();
        cx.background_spawn(async move {
            if let Err(err) = play_import::forget_all(&dir) {
                log::warn!("imported: the library could not be deleted ({err})");
            }
        })
        .detach();
        if let Some(imported) = self.sources.imported.clone() {
            imported.forget();
        }
        self.sources.imported_summary = None;
        self.update_prefs(|prefs| sources::forget(prefs, IMPORTED_ID), cx);
        self.rebuild_hub(cx);
        self.refresh_source_status(cx);
        self.library_sources_changed(cx);
        self.say("Quitaste lo importado", cx);
        cx.notify();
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
        self.sources.form.kind = FormKind::Subsonic;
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

    /// Opens the "Agregar servidor Jellyfin" form, or the editor of the server `editing`.
    pub fn open_jellyfin_form(&mut self, editing: Option<String>, cx: &mut Context<Self>) {
        self.clear_form(cx);
        self.sources.form.kind = FormKind::Jellyfin;
        let kept = editing.as_deref().and_then(|id| match self.sources.config(id).cloned() {
            Some(SourceConfig { name, settings: SourceSettings::Jellyfin(kept), .. }) => Some((name, kept)),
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
        }
        self.sources.screen = Screen::Form;
        if let Some(id) = form_editing(&self.sources) {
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

    /// What is typed in the form right now, as a Subsonic form.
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

    /// What is typed in the form right now, as a Jellyfin form.
    fn jellyfin_values(&self, cx: &App) -> JellyfinForm {
        let form = &self.sources.form;
        let secret_field = match form.auth {
            AuthKind::Password => &form.password,
            AuthKind::ApiKey => &form.api_key,
        };
        JellyfinForm {
            name: form.name.read(cx).text().to_string(),
            url: form.url.read(cx).text().to_string(),
            username: form.username.read(cx).text().to_string(),
            secret: secret_field.read(cx).text().to_string(),
            auth: form.auth,
            allow_invalid_certs: form.allow_invalid_certs,
        }
    }

    /// Checks the form and shows what is wrong next to each field. `true` when it is fine.
    fn check_form(&mut self, values: &SubsonicForm, cx: &mut Context<Self>) -> bool {
        let keep_secret = self.sources.form.editing.is_some() && self.sources.form.has_secret;
        let errors = sources::validate(values, keep_secret);
        self.show_errors(&errors, values.auth, cx)
    }

    /// Checks the Jellyfin form and shows what is wrong next to each field.
    fn check_jellyfin_form(&mut self, values: &JellyfinForm, cx: &mut Context<Self>) -> bool {
        let keep_secret = self.sources.form.editing.is_some() && self.sources.form.has_secret;
        let errors = sources::validate_jellyfin(values, keep_secret);
        self.show_errors(&errors, values.auth, cx)
    }

    fn show_errors(&mut self, errors: &FormErrors, auth: AuthKind, cx: &mut Context<Self>) -> bool {
        let form = &self.sources.form;
        let show = |field: &Entity<TextField>, error: Option<&'static str>, cx: &mut Context<Self>| {
            field.update(cx, |field, cx| field.set_error(error.map(Into::into), cx));
        };
        show(&form.url, errors.url, cx);
        show(&form.username, errors.username, cx);
        let secret_field = match auth {
            AuthKind::Password => form.password.clone(),
            AuthKind::ApiKey => form.api_key.clone(),
        };
        show(&secret_field, errors.secret, cx);
        let fine = errors.is_empty();
        self.sources.form.errors = errors.clone();
        cx.notify();
        fine
    }

    /// "Probar conexión": asks the server who it is, on a background thread.
    pub fn test_subsonic(&mut self, cx: &mut Context<Self>) {
        if self.sources.form.kind == FormKind::Jellyfin {
            self.test_jellyfin(cx);
            return;
        }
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
        if self.sources.form.kind == FormKind::Jellyfin {
            self.save_jellyfin(cx);
            return;
        }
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

    /// "Probar conexión" of the Jellyfin form: asks the server its name and version, on a
    /// background thread.
    pub fn test_jellyfin(&mut self, cx: &mut Context<Self>) {
        if matches!(self.sources.form.test, TestState::Testing) || self.sources.form.saving {
            return;
        }
        let values = self.jellyfin_values(cx);
        if !self.check_jellyfin_form(&values, cx) {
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
                    let kept = sources::jellyfin_settings(&values);
                    let config = sources::jellyfin_config("prueba", &kept, &secret);
                    // The id is only a label here: nothing is added to the hub.
                    play_jellyfin::JellyfinProvider::new("prueba", sources::jellyfin_display_name(&values), config)
                        .and_then(|provider| provider.connect())
                })
                .await;
            this.update(cx, |model, cx| {
                if model.sources.form.test_generation != generation {
                    return;
                }
                model.sources.form.test = match answer {
                    Ok(info) => TestState::Passed(jellyfin_server_text(&info)),
                    Err(error) => TestState::Failed(test_error_text(&error, auth, allow_invalid)),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// "Guardar" of the Jellyfin form: the secret goes to the keyring from a background thread,
    /// then the server joins the list and the hub.
    pub fn save_jellyfin(&mut self, cx: &mut Context<Self>) {
        if self.sources.form.saving {
            return;
        }
        let values = self.jellyfin_values(cx);
        if !self.check_jellyfin_form(&values, cx) {
            return;
        }
        let editing = self.sources.form.editing.clone();
        let id = editing.clone().unwrap_or_else(|| sources::unique_id(&sources::jellyfin_display_name(&values), &self.sources.ids()));
        let config = SourceConfig {
            id: id.clone(),
            name: sources::jellyfin_display_name(&values),
            settings: SourceSettings::Jellyfin(sources::jellyfin_settings(&values)),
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

    // ------------------------------------------------------------ external adapters

    /// Reads the adapters folder again, on a background thread: discovery never executes
    /// anything, it only reads manifests.
    pub fn refresh_external(&mut self, cx: &mut Context<Self>) {
        self.sources.external_generation += 1;
        let generation = self.sources.external_generation;
        self.sources.external_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    let host = providers::external_host();
                    host.discover()
                        .into_iter()
                        .map(|adapter| {
                            let id = adapter.manifest.provider_id.clone();
                            let summary = providers::external_summary_of(host, &id);
                            (adapter, summary)
                        })
                        .map(|(_, summary)| summary)
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |model, cx| {
                if model.sources.external_generation != generation {
                    return;
                }
                model.sources.external_loading = false;
                model.sources.external = found;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Builds one external source again (after turning it on or reactivating it) and puts it in
    /// the hub, on a background thread: the handshake blocks.
    fn rebuild_external(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(config) = self.sources.config(id).cloned() else {
            return;
        };
        if config.kind() != KIND_EXTERNAL {
            return;
        }
        let gain = self.sources.replay_gain;
        let id = id.to_string();
        self.sources.external_busy = Some(id.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let built = cx.background_spawn(async move { providers::build_source(&config, gain) }).await;
            this.update(cx, |model, cx| {
                model.sources.built.insert(id.clone(), built);
                model.rebuild_hub(cx);
                model.refresh_source_status(cx);
                model.refresh_external(cx);
                model.sources.external_busy = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Creates the adapters folder on demand and shows it in the file manager.
    pub fn open_adapters_folder(&mut self, cx: &mut Context<Self>) {
        let dir = settings::external_adapters_dir();
        cx.background_spawn(async move {
            if let Err(error) = std::fs::create_dir_all(&dir) {
                log::warn!("adapters folder: could not be created ({error})");
                return;
            }
            open_path(&dir);
        })
        .detach();
        self.say("Ahí van las carpetas de tus adaptadores", cx);
    }

    /// Opens the system folder picker for an adapter folder and installs what was chosen. The
    /// copy is validated strictly on a background thread; the consent dialog opens afterwards.
    /// Installing never approves and never runs anything.
    pub fn pick_adapter_folder(&mut self, cx: &mut Context<Self>) {
        if self.sources.installing {
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Elige la carpeta del adaptador".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            this.update(cx, |model, cx| model.install_adapter_folder(paths.into_iter().next(), cx))
                .ok();
        })
        .detach();
    }

    fn install_adapter_folder(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(dir) = dir else {
            return;
        };
        self.sources.install_error = None;
        self.sources.uninstalling = None;
        self.sources.installing = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let adapters = settings::external_adapters_dir();
            let installed = cx
                .background_spawn({
                    let adapters = adapters.clone();
                    async move {
                        play_external::ExternalHost::install_from_dir(&dir, &adapters, false)
                    }
                })
                .await;
            match installed {
                Ok(installed) => {
                    this.update(cx, |model, cx| {
                        model.sources.installing = false;
                        model.refresh_external(cx);
                        model.open_consent(&installed.provider_id, cx);
                        cx.notify();
                    })
                    .ok();
                }
                Err(error) => {
                    let message = sources::install_error_text(&error, &adapters);
                    this.update(cx, |model, cx| {
                        model.sources.installing = false;
                        model.sources.install_error = Some(message);
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// Removes an installed adapter: stops it, deletes its folder and revokes its consent. The
    /// first click arms the button, the second removes it. The adapter's own data stays, so a
    /// reinstall finds its login again.
    pub fn uninstall_external(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.sources.uninstalling.as_deref() != Some(id) {
            self.sources.uninstalling = Some(id.to_string());
            self.sources.install_error = None;
            cx.notify();
            return;
        }
        self.sources.uninstalling = None;
        self.sources.external_busy = Some(id.to_string());
        cx.notify();
        let id = id.to_string();
        let adapters = settings::external_adapters_dir();
        cx.spawn(async move |this, cx| {
            let removed = cx
                .background_spawn({
                    let id = id.clone();
                    async move {
                        providers::external_host()
                            .uninstall(&id)
                            .map_err(|error| sources::install_error_text(&error, &adapters))
                    }
                })
                .await;
            this.update(cx, |model, cx| {
                model.sources.external_busy = None;
                match removed {
                    Ok(()) => {
                        model.sources.configs.retain(|other| other.id != id);
                        model.sources.built.remove(&id);
                        settings::save_sources(&model.sources.configs);
                        model.update_prefs(|prefs| sources::forget(prefs, &id), cx);
                        model.rebuild_hub(cx);
                        model.refresh_source_status(cx);
                        model.refresh_external(cx);
                        model.say("Adaptador desinstalado", cx);
                    }
                    Err(message) => {
                        model.sources.install_error = Some(message);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Turns the macOS Seatbelt sandbox of third-party adapters off or back on. Saved to the
    /// settings and applied to the host right away; new activations use it.
    pub fn set_sandbox_off(&mut self, off: bool, cx: &mut Context<Self>) {
        if self.sources.sandbox_off == off {
            return;
        }
        self.sources.sandbox_off = off;
        settings::save_sandbox_off(off);
        providers::external_host()
            .set_sandbox_mode(if off { SandboxMode::Off } else { SandboxMode::Auto });
        cx.notify();
    }

    /// Opens the consent dialog of an adapter: what the host must show before it ever runs.
    pub fn open_consent(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_string();
        self.sources.consent_ack = false;
        self.sources.consent_busy = false;
        // The consent dialog takes over the sheet; landing on the External tab keeps the
        // context when it closes.
        self.sources.tab = SourcesTab::External;
        cx.spawn(async move |this, cx| {
            let request = cx.background_spawn(async move { providers::external_host().consent_request(&id) }).await;
            this.update(cx, |model, cx| match request {
                Ok(request) => {
                    model.sources.consent = Some(request);
                    cx.notify();
                }
                Err(error) => {
                    model.say(external_error_text(&error), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn close_consent(&mut self, cx: &mut Context<Self>) {
        self.sources.consent = None;
        self.sources.consent_ack = false;
        self.sources.consent_busy = false;
        cx.notify();
    }

    /// "Activar" of the consent dialog: remembers the approval and registers the adapter in the
    /// hub, on a background thread. Only with the switch on.
    pub fn approve_and_activate(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.sources.consent.clone() else {
            return;
        };
        if !self.sources.consent_ack || self.sources.consent_busy {
            return;
        }
        self.sources.consent_busy = true;
        cx.notify();
        let gain = self.sources.replay_gain;
        cx.spawn(async move |this, cx| {
            let id = request.provider_id.clone();
            let name = request.name.clone();
            let approved = cx
                .background_spawn({
                    let id = id.clone();
                    async move { providers::external_host().approve(&id) }
                })
                .await;
            if let Err(error) = approved {
                this.update(cx, |model, cx| {
                    model.sources.consent_busy = false;
                    model.say(external_error_text(&error), cx);
                })
                .ok();
                return;
            }
            let config = SourceConfig {
                id: id.clone(),
                name,
                settings: SourceSettings::External(ExternalSettings { added_at: sources::now_secs() }),
            };
            let for_build = config.clone();
            let built = cx.background_spawn(async move { providers::build_source(&for_build, gain) }).await;
            this.update(cx, |model, cx| {
                model.sources.consent_busy = false;
                if built.external.is_none() {
                    // The approval is saved but the adapter did not start: say so and stay open.
                    model.sources.consent = None;
                    model.sources.consent_ack = false;
                    model.refresh_external(cx);
                    model.say("El adaptador no partió. Revisa «Ver registros».", cx);
                    return;
                }
                model.sources.consent = None;
                model.sources.consent_ack = false;
                match model.sources.configs.iter_mut().find(|other| other.id == id) {
                    Some(existing) => *existing = config,
                    None => model.sources.configs.push(config),
                }
                settings::save_sources(&model.sources.configs);
                model.update_prefs(|prefs| sources::set_enabled(prefs, &id, KIND_EXTERNAL, true), cx);
                model.sources.built.insert(id.clone(), built);
                model.rebuild_hub(cx);
                model.refresh_source_status(cx);
                model.refresh_external(cx);
                model.say("Adaptador activado", cx);
            })
            .ok();
        })
        .detach();
    }

    /// "Reactivar": forgets the disabled state of the supervisor and starts the adapter again, on
    /// a background thread.
    pub fn reactivate_external(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_string();
        self.sources.external_busy = Some(id.clone());
        cx.notify();
        let gain = self.sources.replay_gain;
        let config = self.sources.config(&id).cloned();
        let for_rebuild = id.clone();
        // "Activar" means the user wants it on: a source turned off comes back with it.
        self.update_prefs(|prefs| sources::set_enabled(prefs, &id, KIND_EXTERNAL, true), cx);
        cx.spawn(async move |this, cx| {
            let rebuilt = cx
                .background_spawn(async move {
                    let host = providers::external_host();
                    if let Some(provider) = host.active_provider(&for_rebuild) {
                        provider.reactivate();
                    }
                    config.map(|config| providers::build_source(&config, gain))
                })
                .await;
            this.update(cx, |model, cx| {
                model.sources.external_busy = None;
                if let Some(built) = rebuilt {
                    model.sources.built.insert(id.clone(), built);
                    model.rebuild_hub(cx);
                }
                model.refresh_source_status(cx);
                model.refresh_external(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// "Ver registros": the last bytes of the adapter's `stderr`, for the read-only dialog.
    pub fn show_external_logs(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_string();
        self.sources.logs_loading = true;
        self.sources.logs = None;
        cx.notify();
        let for_load = id.clone();
        cx.spawn(async move |this, cx| {
            let text = cx
                .background_spawn(async move {
                    providers::external_host()
                        .active_provider(&for_load)
                        .map(|provider| provider.stderr_log())
                        .unwrap_or_default()
                })
                .await;
            this.update(cx, |model, cx| {
                model.sources.logs_loading = false;
                let text = if text.trim().is_empty() { "Sin registros todavía.".to_string() } else { text };
                // The log is capped by the host, but a pasted text is still cut here.
                let text: String = text.chars().rev().take(8000).collect::<String>().chars().rev().collect();
                model.sources.logs = Some((id, text.clone()));
                model.sources.logs_field.update(cx, |field, cx| field.set_text(text, cx));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn close_external_logs(&mut self, cx: &mut Context<Self>) {
        self.sources.logs = None;
        self.sources.logs_loading = false;
        cx.notify();
    }

    /// Opens the guided login of an adapter: its current sign-in state first, on a background
    /// thread.
    pub fn open_external_auth(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_string();
        self.sources.external_auth = Some(ExternalAuth {
            id: id.clone(),
            name: id.clone(),
            allow_browser_open: false,
            signed_in: None,
            open_url: None,
            field_key: String::new(),
            field_label: String::new(),
            field_secret: false,
            done: false,
            busy: true,
            error: None,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_spawn(async move {
                    let host = providers::external_host();
                    let found = host.discover().into_iter().find(|adapter| adapter.manifest.provider_id == id);
                    let (name, allow_browser_open) = found
                        .map(|adapter| {
                            (adapter.manifest.name.clone(), adapter.manifest.permissions.allow_browser_open)
                        })
                        .unwrap_or((id.clone(), false));
                    let signed_in =
                        host.active_provider(&id).map(|provider| provider.auth_status().ok()).unwrap_or(None);
                    (id, name, allow_browser_open, signed_in)
                })
                .await;
            this.update(cx, |model, cx| {
                let (id, name, allow_browser_open, signed_in) = status;
                model.sources.external_auth = Some(ExternalAuth {
                    id,
                    name,
                    allow_browser_open,
                    signed_in,
                    open_url: None,
                    field_key: String::new(),
                    field_label: String::new(),
                    field_secret: false,
                    done: false,
                    busy: false,
                    error: None,
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn close_external_auth(&mut self, cx: &mut Context<Self>) {
        self.sources.external_auth = None;
        for field in [&self.sources.auth_secret, &self.sources.auth_plain] {
            field.update(cx, |field, cx| field.set_text("", cx));
        }
        cx.notify();
    }

    /// Asks the adapter for its first login step, on a background thread.
    pub fn external_start_login(&mut self, cx: &mut Context<Self>) {
        let Some(auth) = &self.sources.external_auth else {
            return;
        };
        let id = auth.id.clone();
        self.set_auth_busy(true, None, cx);
        cx.spawn(async move |this, cx| {
            let step = cx
                .background_spawn(async move {
                    providers::external_host()
                        .active_provider(&id)
                        .map(|provider| provider.start_login())
                        .unwrap_or(Err(play_provider::ProviderError::Unavailable(
                            "el adaptador no está activo".into(),
                        )))
                })
                .await;
            this.update(cx, |model, cx| {
                model.apply_auth_step(step, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Sends the typed value of the guided login field. The value travels only on the background
    /// thread and the field is cleared right away.
    pub fn external_submit_field(&mut self, cx: &mut Context<Self>) {
        let Some(auth) = &self.sources.external_auth else {
            return;
        };
        let (id, key) = (auth.id.clone(), auth.field_key.clone());
        let value = if auth.field_secret {
            self.sources.auth_secret.read(cx).text().to_string()
        } else {
            self.sources.auth_plain.read(cx).text().to_string()
        };
        for field in [&self.sources.auth_secret, &self.sources.auth_plain] {
            field.update(cx, |field, cx| field.set_text("", cx));
        }
        self.set_auth_busy(true, None, cx);
        cx.spawn(async move |this, cx| {
            let step = cx
                .background_spawn(async move {
                    providers::external_host()
                        .active_provider(&id)
                        .map(|provider| provider.submit_field(&key, &value))
                        .unwrap_or(Err(play_provider::ProviderError::Unavailable(
                            "el adaptador no está activo".into(),
                        )))
                })
                .await;
            this.update(cx, |model, cx| {
                model.apply_auth_step(step, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Forgets the login the adapter keeps in its own data dir, on a background thread.
    pub fn external_logout(&mut self, cx: &mut Context<Self>) {
        let Some(auth) = &self.sources.external_auth else {
            return;
        };
        let id = auth.id.clone();
        self.set_auth_busy(true, None, cx);
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_spawn(async move {
                    providers::external_host()
                        .active_provider(&id)
                        .map(|provider| provider.logout())
                        .unwrap_or(Err(play_provider::ProviderError::Unavailable(
                            "el adaptador no está activo".into(),
                        )))
                })
                .await;
            this.update(cx, |model, cx| {
                match done {
                    Ok(()) => {
                        model.set_auth_busy(false, None, cx);
                        if let Some(auth) = model.sources.external_auth.as_mut() {
                            auth.signed_in = Some(false);
                            auth.open_url = None;
                            auth.done = false;
                        }
                        model.refresh_source_status(cx);
                        cx.notify();
                    }
                    Err(error) => {
                        model.set_auth_busy(false, Some(error.to_string() + "."), cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// "Abrir en el navegador": only opens what the user asked to open, and only when the
    /// manifest allowed it. The host never opens anything by itself.
    pub fn open_auth_url(&mut self, cx: &mut Context<Self>) {
        let (url, allowed) = self
            .sources
            .external_auth
            .as_ref()
            .map(|auth| (auth.open_url.clone(), auth.allow_browser_open))
            .unwrap_or((None, false));
        let Some(url) = url.filter(|url| !url.trim().is_empty()) else {
            return;
        };
        if !allowed {
            self.say("Este adaptador no tiene permitido abrir el navegador", cx);
            return;
        }
        cx.background_spawn(async move {
            open_url(&url);
        })
        .detach();
        self.say("Se abrió en el navegador", cx);
    }

    fn set_auth_busy(&mut self, busy: bool, error: Option<String>, cx: &mut Context<Self>) {
        if let Some(auth) = self.sources.external_auth.as_mut() {
            auth.busy = busy;
            auth.error = error;
        }
        cx.notify();
    }

    fn apply_auth_step(&mut self, step: Result<AuthStep, ProviderError>, cx: &mut Context<Self>) {
        let Some(auth) = self.sources.external_auth.as_mut() else {
            return;
        };
        auth.busy = false;
        match step {
            Ok(AuthStep::OpenUrl(url)) => {
                auth.open_url = Some(url);
                auth.field_key.clear();
                auth.error = None;
            }
            Ok(AuthStep::AskField { key, label, secret }) => {
                auth.open_url = None;
                auth.field_key = key;
                auth.field_label = label;
                auth.field_secret = secret;
                auth.error = None;
            }
            Ok(AuthStep::Done) => {
                auth.open_url = None;
                auth.done = true;
                auth.signed_in = Some(true);
                auth.error = None;
                self.refresh_source_status(cx);
            }
            Err(error) => {
                auth.error = Some(error.to_string() + ".");
            }
        }
        cx.notify();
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
        for field in [self.sources.auth_secret.clone(), self.sources.auth_plain.clone()] {
            cx.subscribe(&field, |model, _, event: &TextFieldEvent, cx| match event {
                TextFieldEvent::Submitted(_) => model.external_submit_field(cx),
                TextFieldEvent::Cancelled => model.close_external_auth(cx),
                TextFieldEvent::Changed(_) => {}
            })
            .detach();
        }
        cx.subscribe(&self.sources.tidal_paste.clone(), |model, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Submitted(_) => model.use_pasted_tidal_url(cx),
            TextFieldEvent::Cancelled => {}
            TextFieldEvent::Changed(_) => {}
        })
        .detach();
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
    } else if built.jellyfin.is_some() {
        KIND_JELLYFIN
    } else if built.external.is_some() {
        KIND_EXTERNAL
    } else {
        KIND_SUBSONIC
    }
}

// ---------------------------------------------------------------- the sheet

/// An element id made at run time.
fn eid(text: String) -> SharedString {
    text.into()
}

/// The font of the progress counts: the same width for every digit, so the numbers do not dance
/// while they change.
fn tabular(weight: FontWeight) -> Font {
    Font {
        family: gpui_m3::theme::FONT_FAMILY.into(),
        features: FontFeatures(std::sync::Arc::new(vec![("tnum".into(), 1)])),
        fallbacks: None,
        weight,
        style: FontStyle::Normal,
    }
}

/// How many imported songs still miss an ISRC, if there is an imported library at all. The
/// "Completar ISRC ahora" buttons only show when this is more than zero.
fn imported_without_isrc(model: &Entity<Model>, cx: &App) -> Option<usize> {
    let provider = model.read(cx).sources.imported.clone()?;
    let (_, _, without_isrc, _) = listen::summarize_library(&provider.snapshot());
    Some(without_isrc)
}

/// The state of an own-library import as a row: a spring bar with tabular counts when `done` of
/// `total` is known, the spinning mark otherwise. Same words either way.
fn import_progress(id: &'static str, busy: &ImportBusy, s: &Scheme) -> AnyElement {
    match *busy {
        ImportBusy::Importing { done, total } | ImportBusy::Enriching { done, total } if total > 0 => div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(LinearProgress::new(id, done as f32 / total as f32))
            .child(
                div()
                    .type_style(BODY_SMALL)
                    .text_color(muted(s))
                    .font(tabular(FontWeight::NORMAL))
                    .child(busy.progress_text()),
            )
            .into_any_element(),
        _ => div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(LoadingIndicator::new().size(px(20.)))
            .child(div().type_style(BODY_MEDIUM).text_color(muted(s)).child(busy.progress_text()))
            .into_any_element(),
    }
}

fn muted(s: &Scheme) -> gpui::Hsla {
    s.on_surface_variant
}

/// Shows a folder in the file manager. Runs on a background thread.
fn open_path(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

/// Opens a url in the browser. Only called when the user pressed the button.
fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd").args(["/c", "start", url]).spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// The sheet that is up, as an element for the dialog layer.
pub fn dialog(model: &Entity<Model>, view_height: f32, cx: &mut App) -> AnyElement {
    let state = model.read(cx);
    if state.sources.logs.is_some() || state.sources.logs_loading {
        return logs_dialog(model, cx);
    }
    if state.sources.external_auth.is_some() {
        return auth_dialog(model, cx);
    }
    if state.sources.consent.is_some() {
        return consent_dialog(model, cx);
    }
    match state.sources.screen {
        Screen::List => list_dialog(model, view_height, cx),
        Screen::Form => form_dialog(model, cx),
    }
}

fn close(model: &Entity<Model>) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let model = model.clone();
    move |_, _, cx| model.update(cx, |model, cx| model.close_sources(cx))
}

fn list_dialog(model: &Entity<Model>, view_height: f32, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let tab = model.read(cx).sources.tab;

    let mut dialog = Dialog::new("sources-sheet")
        .on_dismiss(close(model))
        .icon(icon("server"))
        .title("Fuentes de música")
        .width(px(640.))
        .child(sources_tabs(model, tab));
    match tab {
        SourcesTab::Sources => {
            dialog = dialog
                .child(
                    div()
                        .type_style(BODY_MEDIUM)
                        .text_color(muted(&s))
                        .child("La de arriba es la primera que se prueba para sonar y la que muestran Inicio y Buscar."),
                )
                .child(sources_scroll(model, view_height, &s, cx))
                .action(add_folder_action(model))
                .action(add_server_action(model))
                .action(add_jellyfin_action(model));
        }
        SourcesTab::Import => {
            dialog = dialog.child(import_scroll(model, view_height, &s, cx));
        }
        SourcesTab::External => {
            dialog = dialog.child(external_scroll(model, view_height, &s, cx));
        }
    }
    dialog.action(Button::new("sources-close", "Listo").filled().on_click(close(model))).into_any_element()
}

/// The three tabs of the sheet: sources, own-library imports and external adapters.
fn sources_tabs(model: &Entity<Model>, tab: SourcesTab) -> AnyElement {
    let selected = match tab {
        SourcesTab::Sources => 0,
        SourcesTab::Import => 1,
        SourcesTab::External => 2,
    };
    SegmentedButtons::new(
        "sources-tab",
        [Segment::label("Fuentes"), Segment::label("Importar"), Segment::label("Externas")],
        selected,
    )
    .on_change({
        let model = model.clone();
        move |index, _, cx| {
            model.update(cx, |model, cx| {
                model.sources.tab = match index {
                    1 => SourcesTab::Import,
                    2 => SourcesTab::External,
                    _ => SourcesTab::Sources,
                };
                cx.notify();
            })
        }
    })
    .into_any_element()
}

/// The sources tab: the cards, capped to the window so the sheet never grows past it.
fn sources_scroll(model: &Entity<Model>, view_height: f32, s: &Scheme, cx: &mut App) -> AnyElement {
    let (rows, loading) = {
        let state = model.read(cx);
        let mut rows = sources::rows(&state.prefs, &state.sources.configs);
        // "Importadas" is built in, like YouTube Music, but removable: it stands where the order says.
        let imported = SourceRow {
            id: IMPORTED_ID.to_string(),
            kind: KIND_IMPORTED.to_string(),
            name: IMPORTED_NAME.to_string(),
            enabled: sources::is_enabled(&state.prefs, IMPORTED_ID),
            max_quality: sources::max_quality(&state.prefs, IMPORTED_ID),
            built_in: false,
        };
        let known: Vec<String> = state.sources.ids();
        let at = sources::effective_order(&state.prefs, &known)
            .iter()
            .position(|id| id == IMPORTED_ID)
            .unwrap_or(rows.len())
            .min(rows.len());
        rows.insert(at, imported);
        (rows, state.sources.loading)
    };
    let last = rows.len().saturating_sub(1);

    let mut cards = div().flex().flex_col().gap(px(10.));
    for (index, row) in rows.iter().enumerate() {
        cards = cards.child(source_card(model, row, index == 0, index == last, s, cx));
    }
    if rows.iter().all(|row| row.built_in) && !loading {
        cards = cards.child(
            div()
                .p(px(16.))
                .rounded(corner::LI)
                .bg(s.surface_container)
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().type_emphasized(TITLE_MEDIUM).text_color(s.on_surface).child("Escucha lo tuyo"))
                .child(
                    div()
                        .type_style(BODY_MEDIUM)
                        .text_color(muted(s))
                        .child("Agrega tu servidor Navidrome o Jellyfin, un adaptador externo o una carpeta de música de tu equipo."),
                ),
        );
    }
    if loading {
        cards = cards.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(LoadingIndicator::new().size(px(20.)))
                .child(div().type_style(BODY_MEDIUM).text_color(muted(s)).child("Cargando tus fuentes…")),
        );
    }

    div()
        .id("sources-scroll")
        .max_h(px((view_height - 280.).clamp(240., 900.)))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(cards)
        .into_any_element()
}

/// The import tab: Spotify and Tidal, capped to the window like the other tabs.
fn import_scroll(model: &Entity<Model>, view_height: f32, s: &Scheme, cx: &mut App) -> AnyElement {
    div()
        .id("sources-import-scroll")
        .max_h(px((view_height - 280.).clamp(240., 900.)))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(spotify_section(model, s, cx))
        .child(tidal_section(model, s, cx))
        .into_any_element()
}

/// The external adapters tab, capped to the window like the other tabs.
fn external_scroll(model: &Entity<Model>, view_height: f32, s: &Scheme, cx: &mut App) -> AnyElement {
    div()
        .id("sources-external-scroll")
        .max_h(px((view_height - 280.).clamp(240., 900.)))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(external_section(model, s, cx))
        .into_any_element()
}

fn add_folder_action(model: &Entity<Model>) -> Button {
    let model = model.clone();
    Button::new("sources-add-folder", "Agregar carpeta")
        .tonal()
        .icon("folder-plus")
        .on_click(move |_, _, cx| {
            model.update(cx, |model, cx| model.pick_music_folders(cx));
        })
}

fn add_server_action(model: &Entity<Model>) -> Button {
    let model = model.clone();
    Button::new("sources-add-server", "Agregar servidor").tonal().icon(icon("server")).on_click(
        move |_, _, cx| {
            model.update(cx, |model, cx| model.open_subsonic_form(None, cx));
        },
    )
}

fn add_jellyfin_action(model: &Entity<Model>) -> Button {
    let model = model.clone();
    Button::new("sources-add-jellyfin", "Agregar Jellyfin").tonal().icon(icon("server")).on_click(
        move |_, _, cx| {
            model.update(cx, |model, cx| model.open_jellyfin_form(None, cx));
        },
    )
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
            (KIND_JELLYFIN, Some(SourceSettings::Jellyfin(kept))) => Some(kept.base_url.clone()),
            (KIND_EXTERNAL, _) => Some("Adaptador externo".to_string()),
            (KIND_IMPORTED, _) => state
                .sources
                .imported_summary
                .clone()
                .or(Some("Todavía no hay nada importado".to_string())),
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
        KIND_SUBSONIC | KIND_JELLYFIN | KIND_EXTERNAL => "server",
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

    // The switch lives in the clickable header, so its wrapper swallows the click and the
    // mouse-down: without it both the switch and the card would toggle (the TabStrip close
    // button in gpui-m3 does the same with `stop_propagation`).
    let switch = switch.map(|switch| {
        div()
            .id(eid(format!("source-switch-{id}")))
            .flex_none()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(switch)
            .into_any_element()
    });

    let header = div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .size(px(40.))
                .flex_none()
                .rounded(corner::LI)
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
    if row.kind == KIND_JELLYFIN {
        let needs_login = matches!(status, SourceStatus::NeedsLogin);
        let edit = {
            let (model, id) = (model.clone(), id.clone());
            let button = Button::new(eid(format!("source-edit-{id}")), if needs_login { "Iniciar sesión" } else { "Editar" });
            (if needs_login { button.tonal() } else { button.text() })
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.open_jellyfin_form(Some(id.clone()), cx)))
        };
        actions = actions.child(edit);
    }
    if row.kind == KIND_EXTERNAL {
        let (model_auth, id_auth) = (model.clone(), id.clone());
        actions = actions.child(
            Button::new(eid(format!("source-login-{id}")), "Acceso")
                .text()
                .on_click(move |_, _, cx| model_auth.update(cx, |model, cx| model.open_external_auth(&id_auth, cx))),
        );
        let (model_logs, id_logs) = (model.clone(), id.clone());
        actions = actions.child(
            Button::new(eid(format!("source-logs-{id}")), "Ver registros")
                .text()
                .on_click(move |_, _, cx| model_logs.update(cx, |model, cx| model.show_external_logs(&id_logs, cx))),
        );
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

    // Collapsed by default; a source that needs attention (an error, no session, or a scan
    // running) starts open. The choice lives only in the sheet state.
    let needs_attention = row.enabled
        && matches!(
            status,
            SourceStatus::NeedsLogin | SourceStatus::Unavailable | SourceStatus::Scanning { .. }
        );
    let open = model.read(cx).sources.expanded.get(&id).copied().unwrap_or(needs_attention);
    let toggle = {
        let (model, id) = (model.clone(), id.clone());
        move |open: bool, _: &mut Window, cx: &mut App| {
            model.update(cx, |model, cx| {
                model.sources.expanded.insert(id.clone(), open);
                cx.notify();
            });
        }
    };

    ExpandableCard::new(eid(format!("source-card-{id}")))
        .open(open)
        .on_toggle(toggle)
        .header(header)
        // "Importadas" never sounds itself: the resolver matches its songs with the sources that
        // do, so there is no quality to cap.
        .when(row.kind != KIND_IMPORTED, |card| card.child(quality_row))
        .when_some(scan, |card, scan| card.child(scan))
        .when_some(folder_list, |card, list| card.child(list))
        .child(actions)
        .into_any_element()
}

fn form_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let state = model.read(cx);
    let form = &state.sources.form;
    let (kind, editing, auth, allow_invalid, gain, test, saving) = (
        form.kind,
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
    let jellyfin = kind == FormKind::Jellyfin;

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

    let setting = |id: &'static str, title: &'static str, help: &'static str, control: AnyElement| {
        SettingRow::new(id, title).description(help).control(control)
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
                .rounded(corner::L)
                .bg(s.primary_container)
                .child(Icon::new("check").size(px(18.)).color(s.on_primary_container))
                .child(div().flex_1().type_style(BODY_MEDIUM).text_color(s.on_primary_container).child(text.clone()))
                .into_any_element(),
        ),
        TestState::Failed(text) => Some(
            Banner::new("source-test-failed")
                .warning()
                .icon("alert")
                .text(text.clone())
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
        .when(jellyfin && auth == AuthKind::ApiKey, |col| {
            col.child(
                div()
                    .type_style(BODY_SMALL)
                    .text_color(muted(&s))
                    .child("Recomendada: la clave no expone tu contraseña y sirve para las portadas."),
            )
        })
        .when(auth == AuthKind::Password || jellyfin, |col| col.child(AnyView::from(username)))
        .child(AnyView::from(if auth == AuthKind::Password { password } else { api_key }))
        .when(keep_hint, |col| {
            col.child(
                div().type_style(BODY_SMALL).text_color(muted(&s)).child("Déjalo vacío para conservar el que ya está guardado."),
            )
        })
        .child(setting(
            "source-certs",
            "Aceptar certificados no válidos",
            "Solo para servidores tuyos con certificado propio.",
            certs.into_any_element(),
        ))
        .when(!jellyfin, |col| {
            col.child(setting("source-gain", "Normalizar volumen", "Con ReplayGain, si el servidor lo trae.", gain_choice.into_any_element()))
        })
        .when_some(result, |col, result| col.child(result));

    let back = {
        let model = model.clone();
        Button::new("source-cancel", "Cancelar").text().on_click(move |_, _, cx| model.update(cx, |model, cx| model.close_form(cx)))
    };
    let test_button = {
        let model = model.clone();
        Button::new("source-test", "Probar conexión")
            .outlined()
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
        .title(if editing {
            if jellyfin { "Editar servidor Jellyfin" } else { "Editar servidor" }
        } else if jellyfin {
            "Agregar servidor Jellyfin"
        } else {
            "Agregar servidor"
        })
        .width(px(520.))
        .child(
            div()
                .type_style(BODY_MEDIUM)
                .text_color(muted(&s))
                .child(if jellyfin {
                    "Tu música de Jellyfin, con tus portadas. La contraseña o la clave se guarda en el llavero del sistema."
                } else {
                    "Funciona con Navidrome y con cualquier servidor Subsonic. La contraseña se guarda en el llavero del sistema."
                }),
        )
        .child(fields)
        .action(back)
        .action(test_button)
        .action(save)
        .into_any_element()
}

/// "Importar": copy your own Spotify playlists and library to this machine, once or whenever
/// you ask. Atic Play never touches or plays Spotify audio: the songs sound from your other
/// sources, matched by ISRC or metadata.
fn spotify_section(model: &Entity<Model>, s: &Scheme, cx: &mut App) -> AnyElement {
    let (spotify, client_id) = {
        let state = model.read(cx);
        (state.sources.spotify.clone(), state.sources.client_id.clone())
    };
    let redirect = listen::redirect_uri(SPOTIFY_PORT);

    let mut section = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(16.))
        .rounded(corner::LI)
        .bg(s.surface_container)
        .child(div().type_emphasized(TITLE_MEDIUM).text_color(s.on_surface).child("Importar"))
        .child(
            div()
                .type_style(BODY_MEDIUM)
                .text_color(muted(s))
                .child("Copia TUS playlists y tu biblioteca a este equipo, una sola vez o cuando tú lo pidas. Atic Play no toca ni reproduce el audio de Spotify: las canciones suenan desde tus otras fuentes."),
        )
        .child(
            Banner::new("spotify-single-library")
                .subtle()
                .icon("import")
                .text("«Importadas» es una sola biblioteca: importar reemplaza lo que haya, venga de Spotify o de Tidal."),
        );

    // The state of the work: error, progress or summary.
    if let Some(error) = spotify.error.clone() {
        section = section.child(
            Banner::new("spotify-error").warning().icon("alert").text(error),
        );
    }
    if let Some(busy) = spotify.busy.clone() {
        section = section.child(import_progress("spotify-import", &busy, s));
    }
    if let Some(summary) = spotify.summary.clone() {
        section = section.child(
            div().type_style(BODY_MEDIUM).text_color(s.primary).child(format!("Listo: {summary}")),
        );
    }

    match (spotify.busy.clone(), spotify.auth_url.clone()) {
        // Waiting for the browser redirect: show the link, open it only on demand.
        (Some(ImportBusy::Connecting), Some(url)) => {
            let open = {
                let url = url.clone();
                Button::new("spotify-open", "Abrir en el navegador").tonal().on_click(move |_, _, _| open_url(&url))
            };
            let cancel = {
                let model = model.clone();
                Button::new("spotify-cancel", "Cancelar")
                    .text()
                    .on_click(move |_, _, cx| model.update(cx, |model, _| model.cancel_spotify()))
            };
            section = section
                .child(div().type_style(BODY_MEDIUM).text_color(muted(s)).child("Abre este enlace en tu navegador y autoriza a tu app:"))
                .child(div().type_style(BODY_MEDIUM).text_color(s.on_surface).child(url))
                .child(div().flex().items_center().gap(px(8.)).child(open).child(cancel))
                .child(
                    div()
                        .type_style(BODY_SMALL)
                        .text_color(muted(s))
                        .child("Tienes unos 3 minutos; cerrar la hoja cancela la conexión."),
                );
        }
        // Working: only cancellation is offered.
        (Some(_), _) => {
            let model = model.clone();
            section = section.child(
                Button::new("spotify-cancel", "Cancelar")
                    .text()
                    .on_click(move |_, _, cx| model.update(cx, |model, _| model.cancel_spotify())),
            );
        }
        // Idle, never connected: the client id and the why.
        (None, _) if !spotify.connected => {
            section = section
                .child(
                    div()
                        .type_style(BODY_MEDIUM)
                        .text_color(muted(s))
                        .child("Necesitas tu propio client ID: crea una app en developer.spotify.com (modo desarrollo) y registra esta URI de redirección:"),
                )
                .child(div().type_style(BODY_MEDIUM).text_color(s.on_surface).child(redirect))
                .child(AnyView::from(client_id));
            let connect = {
                let model = model.clone();
                Button::new("spotify-connect", "Conectar con Spotify")
                    .filled()
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.start_spotify_connect(cx)))
            };
            section = section.child(
                div().flex().items_center().gap(px(8.)).child(connect),
            );
            section = section.child(spotify_folder_row(model, s));
        }
        // Idle, connected: import again, enrich, or forget everything.
        (None, _) => {
            let again = {
                let model = model.clone();
                Button::new("spotify-again", "Importar de nuevo")
                    .tonal()
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.import_spotify_again(cx)))
            };
            let folder = spotify_folder_row(model, s);
            let enrich = {
                let model = model.clone();
                Switch::new("spotify-enrich", spotify.enrich).on_toggle(move |on, _, cx| {
                    model.update(cx, |model, cx| {
                        model.sources.spotify.enrich = on;
                        cx.notify();
                    });
                })
            };
            let complete = {
                let model = model.clone();
                Button::new("spotify-complete", "Completar ISRC ahora")
                    .text()
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.enrich_imported(ImportService::Spotify, cx)))
            };
            let disconnect = {
                let model = model.clone();
                let label = if spotify.confirm_disconnect {
                    "¿Desconectar y borrar? Toca de nuevo"
                } else {
                    "Desconectar y borrar datos de Spotify"
                };
                let button = Button::new("spotify-disconnect", label);
                (if spotify.confirm_disconnect { button.filled() } else { button.text() })
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.disconnect_spotify(cx)))
            };
            let show_complete = imported_without_isrc(model, cx).is_some_and(|missing| missing > 0);
            section = section
                .child(div().type_style(BODY_MEDIUM).text_color(s.primary).child("Conectado con Spotify"))
                .child(
                    SettingRow::new("spotify-enrich-row", "Completar ISRC con MusicBrainz")
                        .description("Para las canciones sin ISRC, una petición por segundo.")
                        .control(enrich),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(again)
                        .when(show_complete, |row| row.child(complete)),
                )
                .child(folder)
                .child(
                    div()
                        .type_style(BODY_SMALL)
                        .text_color(muted(s))
                        .child("Desconectar borra los tokens del llavero, el client ID y la biblioteca importada."),
                )
                .child(disconnect);
        }
    }
    section.into_any_element()
}

/// "Importar desde el ZIP/carpeta de Spotify": reads the unzipped data package, with no login.
fn spotify_folder_row(model: &Entity<Model>, s: &Scheme) -> AnyElement {
    let model = model.clone();
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            Button::new("spotify-folder", "Importar desde carpeta…")
                .tonal()
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.pick_spotify_folder(cx))),
        )
        .child(
            div()
                .type_style(BODY_SMALL)
                .text_color(muted(s))
                .child("Con el ZIP de «Download your data» ya descomprimido; no trae ISRC, usa «Completar ISRC» después."),
        )
        .into_any_element()
}

/// "Tidal": copy your own Tidal playlists and favourites to this machine, once or whenever
/// you ask. The audio never leaves Tidal: the songs sound from your library or servers, matched
/// by ISRC or metadata — the same read-only "Importadas" provider Spotify uses.
fn tidal_section(model: &Entity<Model>, s: &Scheme, cx: &mut App) -> AnyElement {
    let (tidal, client_id, paste) = {
        let state = model.read(cx);
        (state.sources.tidal.clone(), state.sources.tidal_client_id.clone(), state.sources.tidal_paste.clone())
    };
    let redirect = play_tidal::redirect_uri(TIDAL_PORT);

    let mut section = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(16.))
        .rounded(corner::LI)
        .bg(s.surface_container)
        .child(div().type_emphasized(TITLE_MEDIUM).text_color(s.on_surface).child("Tidal"))
        .child(
            div()
                .type_style(BODY_MEDIUM)
                .text_color(muted(s))
                .child("Importa tus playlists y favoritos de Tidal. El audio no sale de Tidal: se reproduce desde tu biblioteca o servidores."),
        )
        .child(
            Banner::new("tidal-single-library")
                .subtle()
                .icon("import")
                .text("«Importadas» es una sola biblioteca: importar reemplaza lo que haya, venga de Spotify o de Tidal."),
        );

    // The state of the work: error, progress or summary.
    if let Some(error) = tidal.error.clone() {
        section = section.child(
            Banner::new("tidal-error").warning().icon("alert").text(error),
        );
    }
    if let Some(busy) = tidal.busy.clone() {
        section = section.child(import_progress("tidal-import", &busy, s));
    }
    if let Some(summary) = tidal.summary.clone() {
        section = section.child(
            div().type_style(BODY_MEDIUM).text_color(s.primary).child(format!("Listo: {summary}")),
        );
    }

    match (tidal.busy.clone(), tidal.auth_url.clone()) {
        // Waiting for the browser redirect: show the link, open it only on demand, or take a
        // pasted address when the loopback listener misses the browser.
        (Some(ImportBusy::Connecting), Some(url)) => {
            let open = {
                let url = url.clone();
                Button::new("tidal-open", "Abrir en el navegador").tonal().on_click(move |_, _, _| open_url(&url))
            };
            let cancel = {
                let model = model.clone();
                Button::new("tidal-cancel", "Cancelar")
                    .text()
                    .on_click(move |_, _, cx| model.update(cx, |model, _| model.cancel_tidal()))
            };
            let paste_button = {
                let model = model.clone();
                Button::new("tidal-paste-use", "Usar esta dirección")
                    .tonal()
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.use_pasted_tidal_url(cx)))
            };
            section = section
                .child(div().type_style(BODY_MEDIUM).text_color(muted(s)).child("Abre este enlace en tu navegador y autoriza a tu app:"))
                .child(div().type_style(BODY_MEDIUM).text_color(s.on_surface).child(url))
                .child(div().flex().items_center().gap(px(8.)).child(open).child(cancel))
                .child(
                    div()
                        .type_style(BODY_MEDIUM)
                        .text_color(muted(s))
                        .child("Si el navegador no vuelve a la app, pega aquí la dirección final y usa «Usar esta dirección»:"),
                )
                .child(AnyView::from(paste))
                .child(div().flex().items_center().gap(px(8.)).child(paste_button))
                .child(
                    div()
                        .type_style(BODY_SMALL)
                        .text_color(muted(s))
                        .child("Tienes unos 3 minutos; cerrar la hoja cancela la conexión. Si tu app de Tidal usa otra URI de redirección, cámbiala en la barra del navegador y pega aquí la dirección final."),
                );
        }
        // Working: only cancellation is offered.
        (Some(_), _) => {
            let model = model.clone();
            section = section.child(
                Button::new("tidal-cancel", "Cancelar")
                    .text()
                    .on_click(move |_, _, cx| model.update(cx, |model, _| model.cancel_tidal())),
            );
        }
        // Idle, never connected: the client id and the why.
        (None, _) if !tidal.connected => {
            let docs = Button::new("tidal-dev", "Cómo conseguir un client ID")
                .text()
                .on_click(move |_, _, _| open_url("https://developer.tidal.com"));
            section = section
                .child(
                    div()
                        .type_style(BODY_MEDIUM)
                        .text_color(muted(s))
                        .child("Necesitas tu propio client ID: crea una app en modo desarrollo en developer.tidal.com y registra esta URI de redirección:"),
                )
                .child(div().type_style(BODY_MEDIUM).text_color(s.on_surface).child(redirect))
                .child(AnyView::from(client_id));
            let connect = {
                let model = model.clone();
                Button::new("tidal-connect", "Conectar con Tidal")
                    .filled()
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.start_tidal_connect(cx)))
            };
            section = section.child(
                div().flex().items_center().gap(px(8.)).child(connect).child(docs),
            );
        }
        // Idle, connected: import again, enrich, or forget everything.
        (None, _) => {
            let again = {
                let model = model.clone();
                Button::new("tidal-again", "Importar de nuevo")
                    .tonal()
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.import_tidal_again(cx)))
            };
            let enrich = {
                let model = model.clone();
                Switch::new("tidal-enrich", tidal.enrich).on_toggle(move |on, _, cx| {
                    model.update(cx, |model, cx| {
                        model.sources.tidal.enrich = on;
                        cx.notify();
                    });
                })
            };
            let complete = {
                let model = model.clone();
                Button::new("tidal-complete", "Completar ISRC ahora")
                    .text()
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.enrich_imported(ImportService::Tidal, cx)))
            };
            let disconnect = {
                let model = model.clone();
                let label = if tidal.confirm_disconnect {
                    "¿Desconectar y borrar? Toca de nuevo"
                } else {
                    "Desconectar y borrar datos de Tidal"
                };
                let button = Button::new("tidal-disconnect", label);
                (if tidal.confirm_disconnect { button.filled() } else { button.text() })
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.disconnect_tidal(cx)))
            };
            let show_complete = imported_without_isrc(model, cx).is_some_and(|missing| missing > 0);
            section = section
                .child(div().type_style(BODY_MEDIUM).text_color(s.primary).child("Conectado con Tidal"))
                .child(
                    SettingRow::new("tidal-enrich-row", "Completar ISRC con MusicBrainz")
                        .description("Para las canciones sin ISRC, una petición por segundo.")
                        .control(enrich),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(again)
                        .when(show_complete, |row| row.child(complete)),
                )
                .child(
                    div()
                        .type_style(BODY_SMALL)
                        .text_color(muted(s))
                        .child("Desconectar borra los tokens del llavero, el client ID y la biblioteca importada."),
                )
                .child(disconnect);
        }
    }
    section.into_any_element()
}

/// "Fuentes externas": what an adapter is, the folder that holds them and one card per
/// discovered adapter. Nothing here runs anything: activating goes through the consent dialog.
fn external_section(model: &Entity<Model>, s: &Scheme, cx: &mut App) -> AnyElement {
    let (summaries, loading, busy, installing, install_error) = {
        let state = model.read(cx);
        (
            state.sources.external.clone(),
            state.sources.external_loading,
            state.sources.external_busy.clone(),
            state.sources.installing,
            state.sources.install_error.clone(),
        )
    };
    let mut section = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .pt(px(8.))
        .child(div().type_emphasized(TITLE_MEDIUM).text_color(s.on_surface).child("Fuentes externas"))
        .child(
            div()
                .type_style(BODY_MEDIUM)
                .text_color(muted(s))
                .child("Un adaptador es un programa aparte que trae música de otro servicio."),
        );
    let buttons = {
        let (folder_model, refresh_model, install_model) = (model.clone(), model.clone(), model.clone());
        div().flex().items_center().gap(px(8.))
            .child(
                Button::new("external-open-folder", "Abrir carpeta")
                    .tonal()
                    .icon("folder")
                    .on_click(move |_, _, cx| folder_model.update(cx, |model, cx| model.open_adapters_folder(cx))),
            )
            .child(
                Button::new("external-install", if installing { "Instalando…" } else { "Instalar desde carpeta…" })
                    .tonal()
                    .icon("folder-plus")
                    .disabled(installing)
                    .on_click(move |_, _, cx| install_model.update(cx, |model, cx| model.pick_adapter_folder(cx))),
            )
            .child(
                Button::new("external-refresh", "Actualizar")
                    .text()
                    .icon("refresh")
                    .on_click(move |_, _, cx| refresh_model.update(cx, |model, cx| model.refresh_external(cx))),
            )
            .when(loading || installing, |row| {
                row.child(LoadingIndicator::new().size(px(18.)))
            })
    };
    section = section.child(buttons);
    if let Some(error) = install_error {
        section = section.child(
            Banner::new("external-install-error").warning().icon("alert").text(error),
        );
    }
    section = section.child(sandbox_row(model, s, cx));
    if summaries.is_empty() && !loading {
        section = section.child(
            div()
                .type_style(BODY_SMALL)
                .text_color(muted(s))
                .child("Todavía no hay adaptadores. Tráelo con «Instalar desde carpeta…»."),
        );
    }
    for summary in &summaries {
        section = section.child(external_card(model, summary, busy.as_deref() == Some(summary.id.as_str()), s, cx));
    }
    section.into_any_element()
}

/// The global sandbox switch (advanced): whether third-party adapters run confined. On
/// systems without a sandbox only a note shows, never a switch that would mislead.
fn sandbox_row(model: &Entity<Model>, s: &Scheme, cx: &mut App) -> AnyElement {
    if !sandbox_available() {
        return div()
            .type_style(BODY_SMALL)
            .text_color(muted(s))
            .child("Sandbox no disponible en este sistema.")
            .into_any_element();
    }
    let off = model.read(cx).sources.sandbox_off;
    let switch = {
        let model = model.clone();
        Switch::new("external-sandbox", !off).on_toggle(move |on, _, cx| {
            model.update(cx, |model, cx| model.set_sandbox_off(!on, cx));
        })
    };
    let row = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .p(px(16.))
        .rounded(corner::LI)
        .bg(s.surface_container)
        .child(
            SettingRow::new("external-sandbox-row", "Sandbox de macOS (avanzado)")
                .description("Los adaptadores corren restringidos: sin red salvo los hosts declarados, sin tu llavero ni tus archivos; solo escriben en su carpeta de datos.")
                .control(switch),
        );
    let mut wrap = div().flex().flex_col().gap(px(6.)).child(row);
    if off {
        wrap = wrap.child(
            Banner::new("external-sandbox-off")
                .warning()
                .icon("shield")
                .text("Solo si un adaptador no arranca; el adaptador podrá leer tus archivos."),
        );
    }
    wrap.into_any_element()
}

/// One discovered adapter: who it is, how it is doing and the one thing to do with it.
fn external_card(
    model: &Entity<Model>,
    summary: &ExternalSummary,
    busy: bool,
    s: &Scheme,
    cx: &mut App,
) -> AnyElement {
    use sources::ExternalState;
    let state = ExternalState::of(summary);
    let uninstall_armed = model.read(cx).sources.uninstalling.as_deref() == Some(summary.id.as_str());
    let status_color = match state {
        ExternalState::Active => s.primary,
        ExternalState::Invalid(_) | ExternalState::NeedsApproval | ExternalState::Crashed | ExternalState::Disabled => {
            s.error
        }
        ExternalState::Approved | ExternalState::Unverified => muted(s),
    };
    let subtitle = match &state {
        ExternalState::Invalid(_) => state.text(),
        _ if summary.version.trim().is_empty() => format!("{} · {}", state.text(), summary.id),
        _ => format!("{} · {} · {}", state.text(), summary.id, summary.version),
    };
    let mut actions = div().flex().items_center().gap(px(4.));
    let id = summary.id.clone();
    match &state {
        ExternalState::Invalid(_) => {}
        ExternalState::NeedsApproval => {
            let (model, id) = (model.clone(), id.clone());
            actions = actions.child(
                Button::new(eid(format!("external-approve-{id}")), "Revisar y aprobar")
                    .tonal()
                    .disabled(busy)
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.open_consent(&id, cx))),
            );
        }
        ExternalState::Disabled => {
            let (model, id) = (model.clone(), id.clone());
            actions = actions.child(
                Button::new(eid(format!("external-reactivate-{id}")), if busy { "Reactivando…" } else { "Reactivar" })
                    .tonal()
                    .disabled(busy)
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.reactivate_external(&id, cx))),
            );
        }
        ExternalState::Active | ExternalState::Crashed | ExternalState::Approved => {
            let (logs_model, logs_id) = (model.clone(), id.clone());
            actions = actions.child(
                Button::new(eid(format!("external-logs-{id}")), "Ver registros")
                    .text()
                    .on_click(move |_, _, cx| logs_model.update(cx, |model, cx| model.show_external_logs(&logs_id, cx))),
            );
            if matches!(state, ExternalState::Active | ExternalState::Crashed) {
                let (auth_model, auth_id) = (model.clone(), id.clone());
                actions = actions.child(
                    Button::new(eid(format!("external-auth-{id}")), "Acceso")
                        .text()
                        .on_click(move |_, _, cx| auth_model.update(cx, |model, cx| model.open_external_auth(&auth_id, cx))),
                );
            }
            if matches!(state, ExternalState::Approved) {
                let (start_model, start_id) = (model.clone(), id.clone());
                actions = actions.child(
                    Button::new(eid(format!("external-start-{id}")), "Activar")
                        .tonal()
                        .disabled(busy)
                        .on_click(move |_, _, cx| start_model.update(cx, |model, cx| model.reactivate_external(&start_id, cx))),
                );
            }
        }
        ExternalState::Unverified => {
            let (model, id) = (model.clone(), id.clone());
            actions = actions.child(
                Button::new(eid(format!("external-activate-{id}")), if busy { "Activando…" } else { "Activar" })
                    .tonal()
                    .disabled(busy)
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.open_consent(&id, cx))),
            );
        }
    }
    {
        let (model, id) = (model.clone(), id.clone());
        let label = if uninstall_armed { "¿Desinstalar? Toca de nuevo" } else { "Desinstalar" };
        actions = actions.child(
            Button::new(eid(format!("external-uninstall-{id}")), label)
                .text()
                .disabled(busy)
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.uninstall_external(&id, cx))),
        );
    }
    if busy {
        actions = actions.child(LoadingIndicator::new().size(px(18.)));
    }

    // The state colors stay on the leading icon: Active in primary, the states that need
    // attention (invalid, waiting for approval, crashed, turned off) in error.
    let leading = div()
        .size(px(32.))
        .flex_none()
        .rounded(corner::LI)
        .bg(status_color.opacity(0.12))
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::new(icon("server")).size(px(16.)).color(status_color));
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            ListItem::new(eid(format!("external-{id}")), summary.name.clone())
                .subtitle(subtitle)
                .leading(leading)
                .trailing(actions),
        )
        .child(
            div()
                .pl(px(50.))
                .type_style(BODY_SMALL)
                .text_color(muted(s))
                .child(sources::sandbox_line(
                    sandbox_available(),
                    providers::external_host().sandbox_mode(),
                )),
        )
        .into_any_element()
}

/// The consent dialog: what the adapter is and the warning that it is third-party code, with a
/// switch that enables "Activar". Nothing runs until the user confirms.
fn consent_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (request, ack, busy) = {
        let state = model.read(cx);
        let Some(request) = state.sources.consent.clone() else {
            return list_dialog(model, 800., cx);
        };
        (request, state.sources.consent_ack, state.sources.consent_busy)
    };
    let capabilities = if request.capabilities.is_empty() {
        "sin capacidades declaradas".to_string()
    } else {
        request.capabilities.join(", ")
    };
    let mut permission_chips: Vec<Chip> = Vec::new();
    if !request.network_hosts.is_empty() {
        permission_chips.push(
            Chip::new("external-consent-net", format!("Red: {}", request.network_hosts.join(", ")))
                .icon("plug")
                .inert(true),
        );
    }
    if request.allow_local_file_audio {
        permission_chips.push(
            Chip::new("external-consent-files", "Puede leer archivos de audio locales")
                .icon("folder")
                .inert(true),
        );
    }
    if request.allow_browser_open {
        permission_chips.push(
            Chip::new("external-consent-browser", "Puede pedir abrir el navegador")
                .icon("export")
                .inert(true),
        );
    }
    let line = |label: &str, value: String| {
        div()
            .flex()
            .gap(px(8.))
            .type_style(BODY_MEDIUM)
            .child(div().text_color(muted(&s)).child(label.to_string()))
            .child(div().text_color(s.on_surface).child(value))
    };
    let permissions_block: AnyElement = if permission_chips.is_empty() {
        line("Permisos: ", "sin permisos especiales".to_string()).into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(div().type_style(BODY_MEDIUM).text_color(muted(&s)).child("Permisos:"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .children(permission_chips),
            )
            .into_any_element()
    };
    let ack_switch = {
        let model = model.clone();
        Switch::new("external-consent-ack", ack).on_toggle(move |on, _, cx| {
            model.update(cx, |model, cx| {
                model.sources.consent_ack = on;
                cx.notify();
            });
        })
    };
    let cancel = {
        let model = model.clone();
        Button::new("external-consent-cancel", "Cancelar")
            .disabled(busy)
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.close_consent(cx)))
    };
    // The shortened hash, with a copy button for the full value (the clipboard pattern is the
    // same one the logs dialog uses).
    let full_hash = request.executable_hash.clone();
    let copy_hash = Button::new("external-consent-copy-hash", "Copiar").text().icon("copy").on_click(
        move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(full_hash.clone()));
        },
    );
    let activate = {
        let model = model.clone();
        Button::new("external-consent-ok", if busy { "Activando…" } else { "Activar" })
            .filled()
            .disabled(!ack || busy)
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.approve_and_activate(cx)))
    };

    Dialog::new("external-consent")
        .icon(icon("server"))
        .title(format!("Activar «{}»", request.name))
        .width(px(520.))
        .child(
            Banner::new("external-consent-risk")
                .warning()
                .icon("alert")
                .text(request.warning_es().to_string()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(line("Nombre: ", format!("{} ({})", request.name, request.provider_id)))
                .child(line("Versión: ", if request.version.trim().is_empty() { "desconocida".to_string() } else { request.version.clone() }))
                .child(line("Carpeta: ", request.directory.to_string_lossy().into_owned()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1().child(line(
                            "Programa (sha256): ",
                            sources::short_hash(&request.executable_hash),
                        )))
                        .child(copy_hash),
                )
                .child(line("Hace: ", capabilities))
                .child(permissions_block)
                .child(line("Sandbox: ", sandbox_consent_text())),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(div().flex_1().type_style(BODY_MEDIUM).text_color(s.on_surface).child("Entiendo y confío en este adaptador"))
                .child(ack_switch),
        )
        .action(cancel)
        .action(activate)
        .into_any_element()
}

/// "Ver registros": the last bytes of the adapter's `stderr`, selectable and read-only.
fn logs_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (logs, loading, field) = {
        let state = model.read(cx);
        (state.sources.logs.clone(), state.sources.logs_loading, state.sources.logs_field.clone())
    };
    let title = match &logs {
        Some((id, _)) => format!("Registros de «{id}»"),
        None => "Registros del adaptador".to_string(),
    };
    let body: AnyElement = if loading {
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(LoadingIndicator::new().size(px(20.)))
            .child(div().type_style(BODY_MEDIUM).text_color(muted(&s)).child("Leyendo registros…"))
            .into_any_element()
    } else {
        AnyView::from(field).into_any_element()
    };
    let copy_text = logs.clone().map(|(_, text)| text);
    let copy = {
        Button::new("external-logs-copy", "Copiar")
            .text()
            .icon("copy")
            .disabled(copy_text.is_none())
            .on_click(move |_, _, cx| {
                if let Some(text) = copy_text.clone() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            })
    };
    let close = {
        let model = model.clone();
        Button::new("external-logs-close", "Cerrar")
            .filled()
            .on_click(move |_, _, cx| model.update(cx, |model, cx| model.close_external_logs(cx)))
    };
    Dialog::new("external-logs")
        .icon(icon("server"))
        .title(title)
        .width(px(560.))
        .child(body)
        .action(copy)
        .action(close)
        .into_any_element()
}

/// The guided login of an external adapter: the adapter asks, the app shows.
fn auth_dialog(model: &Entity<Model>, cx: &mut App) -> AnyElement {
    let s = *Theme::of(cx);
    let (auth, secret_field, plain_field) = {
        let state = model.read(cx);
        let Some(auth) = state.sources.external_auth.clone() else {
            return list_dialog(model, 800., cx);
        };
        (auth, state.sources.auth_secret.clone(), state.sources.auth_plain.clone())
    };

    let status_line = match auth.signed_in {
        Some(true) => div().type_style(BODY_MEDIUM).text_color(s.primary).child("Sesión iniciada."),
        Some(false) => div().type_style(BODY_MEDIUM).text_color(muted(&s)).child("Sin sesión en el adaptador."),
        None => div().type_style(BODY_MEDIUM).text_color(muted(&s)).child("Preguntando al adaptador…"),
    };
    let mut body = div().flex().flex_col().gap(px(12.)).child(status_line);
    if auth.busy {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(LoadingIndicator::new().size(px(20.)))
                .child(div().type_style(BODY_MEDIUM).text_color(muted(&s)).child("Hablando con el adaptador…")),
        );
    }
    if let Some(error) = auth.error.clone() {
        body = body.child(
            Banner::new("external-auth-error").warning().icon("alert").text(error),
        );
    }
    if auth.done {
        body = body.child(
            div()
                .type_style(BODY_MEDIUM)
                .text_color(muted(&s))
                .child("Listo. Puedes cerrar este diálogo."),
        );
    } else if let Some(url) = auth.open_url.clone() {
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .type_style(BODY_MEDIUM)
                        .text_color(s.on_surface)
                        .child("Este adaptador pide entrar desde su página. Ábrela tú:"),
                )
                .child(div().type_style(BODY_SMALL).text_color(muted(&s)).child(url.clone())),
        );
        if auth.allow_browser_open {
            let model = model.clone();
            body = body.child(
                Button::new("external-auth-open", "Abrir en el navegador")
                    .tonal()
                    .disabled(auth.busy)
                    .on_click(move |_, _, cx| model.update(cx, |model, cx| model.open_auth_url(cx))),
            );
        }
        // After opening the page the user comes back and continues here.
        let model = model.clone();
        body = body.child(
            Button::new("external-auth-next", "Ya entré, seguir")
                .tonal()
                .disabled(auth.busy)
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.external_start_login(cx))),
        );
    } else if !auth.field_key.is_empty() {
        body = body.child(AnyView::from(if auth.field_secret { secret_field } else { plain_field }));
        let model = model.clone();
        body = body.child(
            Button::new("external-auth-send", "Continuar")
                .filled()
                .disabled(auth.busy)
                .on_click(move |_, _, cx| model.update(cx, |model, cx| model.external_submit_field(cx))),
        );
    } else if !auth.busy {
        let (start_model, logout_model) = (model.clone(), model.clone());
        body = body.child(
            div().flex().items_center().gap(px(8.))
                .child(
                    Button::new("external-auth-start", "Empezar")
                        .tonal()
                        .on_click(move |_, _, cx| start_model.update(cx, |model, cx| model.external_start_login(cx))),
                )
                .when(auth.signed_in == Some(true), |row| {
                    row.child(
                        Button::new("external-auth-logout", "Cerrar sesión")
                            .text()
                            .on_click(move |_, _, cx| {
                                logout_model.update(cx, |model, cx| model.external_logout(cx))
                            }),
                    )
                }),
        );
    }

    let close = {
        let model = model.clone();
        Button::new("external-auth-close", "Cerrar").on_click(move |_, _, cx| {
            model.update(cx, |model, cx| model.close_external_auth(cx))
        })
    };
    Dialog::new("external-auth")
        .icon(icon("server"))
        .title(format!("Acceso de «{}»", auth.name))
        .width(px(520.))
        .child(body)
        .action(close)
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
        let built = Built { provider: Arc::new(unusable), subsonic: None, jellyfin: None, external: None, local: None };
        assert_eq!(built_kind(&built), KIND_SUBSONIC);
    }

    #[test]
    fn the_jellyfin_server_says_its_name_and_version() {
        let jelly = play_jellyfin::ServerInfo { name: "Jellyfin Server".into(), version: Some("10.10.3".into()) };
        assert_eq!(jellyfin_server_text(&jelly), "Conectado a Jellyfin Server 10.10.3");
        let unnamed = play_jellyfin::ServerInfo { name: "  ".into(), version: Some("10.10.3".into()) };
        assert_eq!(jellyfin_server_text(&unnamed), "Conectado al servidor");
        let unversioned = play_jellyfin::ServerInfo { name: "Jellyfin Server".into(), version: None };
        assert_eq!(jellyfin_server_text(&unversioned), "Conectado a Jellyfin Server");
    }

    #[test]
    fn external_failures_read_as_short_spanish_sentences() {
        use play_external::{ExternalError, RpcError};
        assert_eq!(
            external_error_text(&ExternalError::ConsentRequired),
            "Falta aprobar este adaptador antes de usarlo."
        );
        assert!(external_error_text(&ExternalError::HashChanged).contains("apruébalo de nuevo"));
        assert!(external_error_text(&ExternalError::Disabled).contains("desactivado"));
        assert_eq!(external_error_text(&ExternalError::Invalid("x".into())), "El adaptador no es válido.");
        assert_eq!(
            external_error_text(&ExternalError::Adapter(RpcError::new(1001, "unauthorized"))),
            "Falta iniciar sesión."
        );
        // No technical detail leaks into the sentence.
        for error in [
            ExternalError::Unavailable("todo: /tmp/x (hash abc)".into()),
            ExternalError::Network("dns: 1.2.3.4".into()),
            ExternalError::Invalid("C:\\adapter\\x".into()),
        ] {
            let text = external_error_text(&error);
            assert!(!text.contains("/tmp") && !text.contains("abc") && !text.contains("1.2.3.4"), "{text}");
        }
    }
}
