//! The music sources the user set up, as plain data: what `settings.json` keeps about them (never
//! a secret), the ids they get, their order of preference, the per-source quality caps and the
//! form that adds a Subsonic server.
//!
//! Everything here is pure: no network, no keyring, no window. The parts that talk to the world
//! live in [`crate::sources_ui`] and [`crate::providers`].
//!
//! Where each thing is kept:
//! * `settings.json › sources`: one [`SourceConfig`] per server or local library (name and
//!   per-kind fields). The password or API key is NOT here: it goes to the keyring through
//!   `play_account::save_provider_secret`, under the source's id.
//! * `settings.json › music`: [`Prefs`] of `play-provider`, which already holds whether each
//!   provider is enabled, its quality cap and the order of preference (`audio.order`).

use std::fmt;
use std::path::PathBuf;

use play_external::{ExternalError, SandboxMode};
use play_provider::{Prefs, ProviderConfig, Quality, ids::is_valid_provider_id};
use play_subsonic::{Auth, ReplayGainMode, SubsonicConfig};
use serde::{Deserialize, Serialize};
use crate::providers::{FAKE_ID, IMPORTED_ID, YTM_ID, YTM_KIND};

pub const KIND_SUBSONIC: &str = "subsonic";
pub const KIND_JELLYFIN: &str = "jellyfin";
pub const KIND_EXTERNAL: &str = "external";
pub const KIND_LOCAL: &str = "local";
/// The read-only provider of the user's own imports ("Importadas"). It has no settings entry:
/// it is built in, like YouTube Music, and lives in `settings::imported_path`.
pub const KIND_IMPORTED: &str = "imported";

/// The longest id we make from a name.
const MAX_ID_LEN: usize = 32;

// ---------------------------------------------------------------- what is kept

/// How a Subsonic server is told who the user is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    #[default]
    Password,
    ApiKey,
}

/// Which ReplayGain value evens out the volume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GainChoice {
    #[default]
    Track,
    Album,
}

impl GainChoice {
    pub fn subsonic(self) -> ReplayGainMode {
        match self {
            GainChoice::Track => ReplayGainMode::Track,
            GainChoice::Album => ReplayGainMode::Album,
        }
    }

    pub fn local(self) -> play_local::GainMode {
        match self {
            GainChoice::Track => play_local::GainMode::Track,
            GainChoice::Album => play_local::GainMode::Album,
        }
    }
}

/// What the app remembers about a Subsonic / Navidrome server, apart from its secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubsonicSettings {
    pub base_url: String,
    pub username: String,
    pub auth: AuthKind,
    pub allow_invalid_certs: bool,
    pub replay_gain: GainChoice,
}

impl Default for SubsonicSettings {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            username: String::new(),
            auth: AuthKind::Password,
            allow_invalid_certs: false,
            replay_gain: GainChoice::Track,
        }
    }
}

/// The folders of a local library.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSettings {
    pub folders: Vec<String>,
}

/// What the app remembers about a Jellyfin server, apart from its secret.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JellyfinSettings {
    pub base_url: String,
    pub username: String,
    pub auth: AuthKind,
    pub allow_invalid_certs: bool,
}

/// What the app remembers about an approved external adapter: when it was added. The approval
/// itself (hash and permissions) lives in `external-consent.json`, handled by `ConsentStore`;
/// secrets never reach this file because the adapter keeps its own tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalSettings {
    /// Seconds since the epoch, as text; empty when an old file did not keep it.
    pub added_at: String,
}

impl LocalSettings {
    pub fn paths(&self) -> Vec<PathBuf> {
        self.folders.iter().map(PathBuf::from).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceSettings {
    Subsonic(SubsonicSettings),
    Jellyfin(JellyfinSettings),
    External(ExternalSettings),
    Local(LocalSettings),
}

/// One source the user added: `{id, kind, name, ...fields of the kind}` in the file. Whether it
/// is enabled and its quality cap are in [`Prefs::providers`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceConfig {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(flatten)]
    pub settings: SourceSettings,
}

impl SourceConfig {
    pub fn kind(&self) -> &'static str {
        match self.settings {
            SourceSettings::Subsonic(_) => KIND_SUBSONIC,
            SourceSettings::Jellyfin(_) => KIND_JELLYFIN,
            SourceSettings::External(_) => KIND_EXTERNAL,
            SourceSettings::Local(_) => KIND_LOCAL,
        }
    }
}

/// Reads a list of sources one by one: an entry that does not read, has an id that cannot be
/// routed, or repeats an earlier id, is left out without losing the rest.
pub fn parse_list(value: &serde_json::Value) -> Vec<SourceConfig> {
    let Some(rows) = value.as_array() else {
        return Vec::new();
    };
    clean(rows.iter().filter_map(|row| serde_json::from_value(row.clone()).ok()).collect())
}

/// Drops the entries with an unusable or repeated id and gives a name to the ones without.
pub fn clean(sources: Vec<SourceConfig>) -> Vec<SourceConfig> {
    let mut kept: Vec<SourceConfig> = Vec::with_capacity(sources.len());
    for mut source in sources {
        let reserved = source.id == YTM_ID || source.id == FAKE_ID || source.id == IMPORTED_ID;
        if !is_valid_provider_id(&source.id) || reserved || kept.iter().any(|seen| seen.id == source.id) {
            continue;
        }
        if source.name.trim().is_empty() {
            source.name = source.id.clone();
        }
        kept.push(source);
    }
    kept
}

// ---------------------------------------------------------------- ids

/// A provider id out of a name: lowercase ascii letters and digits joined by `-`
/// ("Mi Navidrome" is `mi-navidrome`, "Música de casa" is `musica-de-casa`). Never empty.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().chars().flat_map(char::to_lowercase) {
        let ch = fold(ch);
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    let cut: String = out.chars().take(MAX_ID_LEN).collect();
    let cut = cut.trim_end_matches('-');
    if cut.is_empty() { "fuente".to_string() } else { cut.to_string() }
}

/// The ascii letter a Latin letter with a mark stands for; anything else as it is.
fn fold(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
        'ú' | 'ù' | 'û' | 'ü' => 'u',
        'ñ' => 'n',
        'ç' => 'c',
        other => other,
    }
}

/// An id made from `name` that no id in `taken` has, and that the hub accepts: the slug, then
/// `slug-2`, `slug-3`… The ids of the built-in providers are always taken.
pub fn unique_id(name: &str, taken: &[String]) -> String {
    let is_taken = |id: &str| id == YTM_ID || id == FAKE_ID || id == IMPORTED_ID || taken.iter().any(|other| other == id);
    let base = slug(name);
    if !is_taken(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !is_taken(candidate))
        .unwrap_or(base)
}

// ---------------------------------------------------------------- order, caps and switches

/// The ids of `known` in the order of preference: the ones `prefs.audio.order` lists (leaving
/// out what is not known), then the others in the order they come in.
pub fn effective_order(prefs: &Prefs, known: &[String]) -> Vec<String> {
    let mut order: Vec<String> = Vec::with_capacity(known.len());
    for id in &prefs.audio.order {
        if known.contains(id) && !order.contains(id) {
            order.push(id.clone());
        }
    }
    for id in known {
        if !order.contains(id) {
            order.push(id.clone());
        }
    }
    order
}

/// Moves `id` one place up or down in the order of preference and saves the whole order in
/// `prefs.audio.order`. `false` when it is already at that end or unknown.
pub fn move_source(prefs: &mut Prefs, known: &[String], id: &str, up: bool) -> bool {
    let mut order = effective_order(prefs, known);
    let Some(at) = order.iter().position(|other| other == id) else {
        return false;
    };
    let to = if up { at.checked_sub(1) } else { Some(at + 1).filter(|to| *to < order.len()) };
    let Some(to) = to else {
        return false;
    };
    order.swap(at, to);
    prefs.audio.order = order;
    true
}

/// The qualities the user can pick as a cap, from the smallest to the best.
pub const CAP_CHOICES: [Quality; 4] = [Quality::Normal, Quality::High, Quality::Lossless, Quality::HiRes];

/// Short names for the segmented buttons (the long ones do not fit four to a row).
pub fn quality_name(quality: Quality) -> &'static str {
    match quality {
        Quality::Low => "Baja",
        Quality::Normal => "Normal",
        Quality::High => "Alta",
        Quality::Lossless => "Sin pérdida",
        Quality::HiRes => "Hi-Res",
    }
}

/// The segment a cap shows as: a `Low` that somebody wrote by hand shows as the smallest one.
pub fn cap_index(quality: Quality) -> usize {
    CAP_CHOICES.iter().position(|choice| *choice == quality).unwrap_or(0)
}

pub fn cap_from_index(index: usize) -> Quality {
    CAP_CHOICES.get(index).copied().unwrap_or(Quality::HiRes)
}

/// The caps the data saver can have.
pub const SAVER_CHOICES: [Quality; 3] = [Quality::Low, Quality::Normal, Quality::High];

pub fn saver_index(quality: Quality) -> usize {
    SAVER_CHOICES.iter().position(|choice| *choice == quality).unwrap_or(1)
}

pub fn saver_from_index(index: usize) -> Quality {
    SAVER_CHOICES.get(index).copied().unwrap_or(Quality::Normal)
}

/// The settings of one provider, created when there are none.
fn config_mut<'a>(prefs: &'a mut Prefs, id: &str, kind: &str) -> &'a mut ProviderConfig {
    let at = match prefs.providers.iter().position(|config| config.id == id) {
        Some(at) => at,
        None => {
            prefs.providers.push(ProviderConfig {
                id: id.to_string(),
                kind: kind.to_string(),
                ..ProviderConfig::default()
            });
            prefs.providers.len() - 1
        }
    };
    &mut prefs.providers[at]
}

/// A provider with no entry is on, as `Prefs::config` documents.
pub fn is_enabled(prefs: &Prefs, id: &str) -> bool {
    prefs.config(id).is_none_or(|config| config.enabled)
}

pub fn set_enabled(prefs: &mut Prefs, id: &str, kind: &str, enabled: bool) {
    config_mut(prefs, id, kind).enabled = enabled;
}

pub fn max_quality(prefs: &Prefs, id: &str) -> Quality {
    prefs.config(id).map_or(Quality::HiRes, |config| config.max_quality)
}

pub fn set_max_quality(prefs: &mut Prefs, id: &str, kind: &str, quality: Quality) {
    config_mut(prefs, id, kind).max_quality = quality;
}

/// Forgets everything the preferences know about a provider that was removed.
pub fn forget(prefs: &mut Prefs, id: &str) {
    prefs.providers.retain(|config| config.id != id);
    prefs.audio.order.retain(|other| other != id);
}

// ---------------------------------------------------------------- the list the sheet shows

/// One line of the sources sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRow {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub max_quality: Quality,
    /// YouTube Music is always there: it has the account, so it cannot be turned off or removed.
    pub built_in: bool,
}

/// YouTube Music and the sources the user added, in the order of preference.
pub fn rows(prefs: &Prefs, sources: &[SourceConfig]) -> Vec<SourceRow> {
    let mut known = vec![YTM_ID.to_string()];
    known.extend(sources.iter().map(|source| source.id.clone()));
    effective_order(prefs, &known)
        .into_iter()
        .filter_map(|id| {
            if id == YTM_ID {
                return Some(SourceRow {
                    id,
                    kind: YTM_KIND.into(),
                    name: "YouTube Music".into(),
                    enabled: true,
                    max_quality: max_quality(prefs, YTM_ID),
                    built_in: true,
                });
            }
            let source = sources.iter().find(|source| source.id == id)?;
            Some(SourceRow {
                enabled: is_enabled(prefs, &id),
                max_quality: max_quality(prefs, &id),
                kind: source.kind().to_string(),
                name: source.name.clone(),
                built_in: false,
                id,
            })
        })
        .collect()
}

// ---------------------------------------------------------------- the Subsonic form

/// What the "Agregar servidor" form holds. The secret is only here while the form is open.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SubsonicForm {
    pub name: String,
    pub url: String,
    pub username: String,
    pub secret: String,
    pub auth: AuthKind,
    pub allow_invalid_certs: bool,
    pub replay_gain: GainChoice,
}

impl fmt::Debug for SubsonicForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubsonicForm")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("username", &self.username)
            .field("secret", &"<redacted>")
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

/// What is wrong with each field, in words for the user. `None` is fine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormErrors {
    pub url: Option<&'static str>,
    pub username: Option<&'static str>,
    pub secret: Option<&'static str>,
}

impl FormErrors {
    pub fn is_empty(&self) -> bool {
        self.url.is_none() && self.username.is_none() && self.secret.is_none()
    }
}

/// The address as it is kept: `https://` when none was typed, no spaces, no trailing slash.
pub fn normalize_url(raw: &str) -> Result<String, &'static str> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("Escribe la dirección del servidor");
    }
    if raw.chars().any(char::is_whitespace) {
        return Err("La dirección no puede tener espacios");
    }
    let with_scheme = if raw.contains("://") { raw.to_string() } else { format!("https://{raw}") };
    let (scheme, rest) = with_scheme.split_once("://").unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err("Debe empezar con http:// o https://");
    }
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let host = rest.split('/').next().unwrap_or_default();
    if host.contains('@') {
        return Err("Quita el usuario y la contraseña de la dirección");
    }
    if host.is_empty() || host.starts_with(':') {
        return Err("Falta el nombre del servidor");
    }
    Ok(format!("{}://{}", scheme.to_ascii_lowercase(), rest.trim_end_matches('/')))
}

/// Checks the form. `keep_secret` is for editing a server whose secret is already saved: an
/// empty field then means "keep the one I have".
pub fn validate(form: &SubsonicForm, keep_secret: bool) -> FormErrors {
    let mut errors = FormErrors { url: normalize_url(&form.url).err(), ..FormErrors::default() };
    if form.auth == AuthKind::Password && form.username.trim().is_empty() {
        errors.username = Some("Escribe tu usuario");
    }
    if form.secret.trim().is_empty() && !keep_secret {
        errors.secret = Some(match form.auth {
            AuthKind::Password => "Escribe tu contraseña",
            AuthKind::ApiKey => "Escribe la clave de API",
        });
    }
    errors
}

/// The name shown for a server: what was typed, or else its host.
pub fn display_name(form: &SubsonicForm) -> String {
    let typed = form.name.trim();
    if !typed.is_empty() {
        return typed.to_string();
    }
    normalize_url(&form.url)
        .ok()
        .and_then(|url| {
            let rest = url.split_once("://")?.1.to_string();
            Some(rest.split('/').next()?.to_string())
        })
        .unwrap_or_else(|| "Servidor".to_string())
}

/// The part of the form that is kept in `settings.json`.
pub fn subsonic_settings(form: &SubsonicForm) -> SubsonicSettings {
    SubsonicSettings {
        base_url: normalize_url(&form.url).unwrap_or_else(|_| form.url.trim().to_string()),
        username: form.username.trim().to_string(),
        auth: form.auth,
        allow_invalid_certs: form.allow_invalid_certs,
        replay_gain: form.replay_gain,
    }
}

/// The configuration the Subsonic adapter takes, from what is kept and the secret.
pub fn subsonic_config(settings: &SubsonicSettings, secret: &str) -> SubsonicConfig {
    let auth = match settings.auth {
        AuthKind::Password => Auth::Password(secret.to_string()),
        AuthKind::ApiKey => Auth::ApiKey(secret.to_string()),
    };
    let mut config = SubsonicConfig::new(settings.base_url.clone(), settings.username.clone(), auth);
    config.allow_invalid_certs = settings.allow_invalid_certs;
    config.replay_gain = settings.replay_gain.subsonic();
    config
}

// ---------------------------------------------------------------- the Jellyfin form

/// What the "Agregar servidor Jellyfin" form holds. The secret is only here while the form is open.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct JellyfinForm {
    pub name: String,
    pub url: String,
    pub username: String,
    pub secret: String,
    pub auth: AuthKind,
    pub allow_invalid_certs: bool,
}

impl fmt::Debug for JellyfinForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JellyfinForm")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("username", &self.username)
            .field("secret", &"<redacted>")
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

/// Checks the Jellyfin form. `keep_secret` is for editing a server whose secret is already saved:
/// an empty field then means "keep the one I have". The user is always needed: an API key
/// belongs to one user of the server. An empty password is allowed: home servers often have a
/// user without one, and trying it is what says whether it works.
pub fn validate_jellyfin(form: &JellyfinForm, keep_secret: bool) -> FormErrors {
    let mut errors = FormErrors { url: normalize_url(&form.url).err(), ..FormErrors::default() };
    if form.username.trim().is_empty() {
        errors.username = Some("Escribe tu usuario");
    }
    if form.auth == AuthKind::ApiKey && form.secret.trim().is_empty() && !keep_secret {
        errors.secret = Some("Escribe la clave de API");
    }
    errors
}

/// The name shown for a Jellyfin server: what was typed, or else its host.
pub fn jellyfin_display_name(form: &JellyfinForm) -> String {
    let typed = form.name.trim();
    if !typed.is_empty() {
        return typed.to_string();
    }
    normalize_url(&form.url)
        .ok()
        .and_then(|url| {
            let rest = url.split_once("://")?.1.to_string();
            Some(rest.split('/').next()?.to_string())
        })
        .unwrap_or_else(|| "Servidor".to_string())
}

/// The part of the Jellyfin form that is kept in `settings.json`.
pub fn jellyfin_settings(form: &JellyfinForm) -> JellyfinSettings {
    JellyfinSettings {
        base_url: normalize_url(&form.url).unwrap_or_else(|_| form.url.trim().to_string()),
        username: form.username.trim().to_string(),
        auth: form.auth,
        allow_invalid_certs: form.allow_invalid_certs,
    }
}

/// The configuration the Jellyfin adapter takes, from what is kept and the secret. The device id
/// is stable per source so the server does not pile up a session per start.
pub fn jellyfin_config(id: &str, settings: &JellyfinSettings, secret: &str) -> play_jellyfin::JellyfinConfig {
    let auth = match settings.auth {
        AuthKind::Password => play_jellyfin::Auth::Password(secret.to_string()),
        AuthKind::ApiKey => play_jellyfin::Auth::ApiKey(secret.to_string()),
    };
    let mut config = play_jellyfin::JellyfinConfig::new(settings.base_url.clone(), settings.username.clone(), auth);
    config.allow_invalid_certs = settings.allow_invalid_certs;
    config.device_id = format!("atic-play-{id}");
    config
}

// ---------------------------------------------------------------- the external adapters

/// What the sheet knows about one discovered adapter, without touching its process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Whether the stored consent covers the manifest and hash of right now.
    pub approved: bool,
    /// Whether its provider is registered in the hub right now.
    pub active: bool,
    /// Whether its process is running right now.
    pub running: bool,
    /// Whether the supervisor gave up after repeated crashes.
    pub disabled: bool,
    /// Whether the process died and waits for a respawn.
    pub crashed: bool,
    /// Whether the executable changed since the approval.
    pub hash_changed: bool,
    /// Why the adapter cannot run (`None` when it is runnable once approved).
    pub problem: Option<String>,
}

/// How one discovered adapter is doing, for the "Fuentes externas" section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalState {
    /// The manifest cannot be used; the reason travels along.
    Invalid(String),
    /// The executable changed since the approval: needs a new approval, never starts.
    NeedsApproval,
    /// Approved and registered in the hub, process running.
    Active,
    /// Approved and registered, but the process died and waits for a respawn.
    Crashed,
    /// The supervisor gave up after repeated crashes; needs a manual reactivation.
    Disabled,
    /// Approved but not in the hub (the user turned the source off).
    Approved,
    /// Never approved.
    Unverified,
}

impl ExternalState {
    /// From a summary of the discovery, the consent and the supervisor. A broken manifest wins
    /// over everything else; a changed hash wins over the approval.
    pub fn of(summary: &ExternalSummary) -> Self {
        if let Some(problem) = summary.problem.clone().filter(|problem| !problem.trim().is_empty()) {
            return ExternalState::Invalid(problem);
        }
        if summary.hash_changed {
            return ExternalState::NeedsApproval;
        }
        if summary.disabled {
            return ExternalState::Disabled;
        }
        if summary.active && summary.running {
            return ExternalState::Active;
        }
        if summary.active && summary.crashed {
            return ExternalState::Crashed;
        }
        if summary.approved {
            return ExternalState::Approved;
        }
        ExternalState::Unverified
    }

    pub fn text(&self) -> String {
        match self {
            ExternalState::Invalid(problem) => format!("Manifiesto inválido: {problem}"),
            ExternalState::NeedsApproval => "Requiere aprobar de nuevo".into(),
            ExternalState::Active => "Activo".into(),
            ExternalState::Crashed => "Caído".into(),
            ExternalState::Disabled => "Desactivado por fallos".into(),
            ExternalState::Approved => "Aprobado".into(),
            ExternalState::Unverified => "Sin verificar".into(),
        }
    }
}

/// Whether the host may start the adapter: only when the stored consent covers the manifest and
/// hash of right now and nothing says it cannot run. Discovery and opening the app never start
/// anything through any other path.
pub fn may_start_adapter(summary: &ExternalSummary) -> bool {
    summary.problem.as_ref().is_none_or(|problem| problem.trim().is_empty())
        && summary.approved
        && !summary.hash_changed
}

// ---------------------------------------------------------------- the own-library imports (Spotify, Tidal)

/// What an own-library import is doing, for the "Importar" section. Both services share it:
/// the login waits for the browser, the download copies the library, the enrichment completes
/// ISRCs with MusicBrainz.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ImportBusy {
    /// Waiting for the browser redirect; the url is in the import state.
    #[default]
    Connecting,
    /// Downloading the library (`done` of `total` playlists, when known).
    Importing { done: usize, total: usize },
    /// Completing ISRCs with MusicBrainz (`done` of `total` songs).
    Enriching { done: usize, total: usize },
}

impl ImportBusy {
    pub fn progress_text(&self) -> String {
        match self {
            ImportBusy::Connecting => "Esperando tu autorización en el navegador…".to_string(),
            ImportBusy::Importing { done, total } if *total > 0 => {
                format!("Copiando playlists {done} de {total}…")
            }
            ImportBusy::Importing { .. } => "Copiando tu biblioteca…".to_string(),
            ImportBusy::Enriching { done, total } if *total > 0 => {
                format!("Completando ISRC {done} de {total}…")
            }
            ImportBusy::Enriching { .. } => "Completando ISRC…".to_string(),
        }
    }
}

/// Reads the authorization `code` out of a Tidal redirect address the user pasted by hand.
/// The loopback listener misses the redirect when the port is busy or the browser runs
/// elsewhere; the pasted address carries the same `code` and `state`. Only a `code` whose
/// `state` equals `expected_state` is accepted. Words for the user, never the address.
pub fn tidal_code_from_pasted(url: &str, expected_state: &str) -> Result<String, &'static str> {
    use play_import::ImportError;
    match play_tidal::parse_callback_url(url, expected_state) {
        Ok(code) => Ok(code),
        Err(ImportError::Cancelled) => Err("Se canceló la autorización en Tidal"),
        Err(_) => Err("Esa dirección no trae un código válido"),
    }
}

/// Whether a third-party adapter runs confined, for its card and its consent dialog.
pub fn sandbox_line(available: bool, mode: SandboxMode) -> &'static str {
    if !available {
        return "Sandbox no disponible en este sistema.";
    }
    match mode {
        SandboxMode::Auto => "Sandbox de macOS: activado.",
        SandboxMode::Off => "Sin sandbox: el adaptador podrá leer tus archivos.",
    }
}

/// Why installing an adapter folder failed, in words that say what to do. It never carries
/// internal paths (the adapters folder, staging dirs) or secrets: the offending absolute
/// prefix is replaced by what the user knows.
pub fn install_error_text(error: &ExternalError, adapters_dir: &std::path::Path) -> String {
    let utter = |detail: &str| utter_install_detail(detail, adapters_dir);
    match error {
        ExternalError::ConsentRequired => "Falta aprobar este adaptador antes de usarlo.".to_string(),
        ExternalError::HashChanged => "El programa del adaptador cambió. Revísalo y apruébalo de nuevo.".to_string(),
        ExternalError::Incompatible => "El adaptador habla otra versión del protocolo. Actualízalo.".to_string(),
        ExternalError::Disabled => "El adaptador se cayó varias veces y quedó desactivado. Reactívalo.".to_string(),
        ExternalError::Invalid(detail) => utter(detail),
        ExternalError::Unavailable(detail) => utter(detail),
        ExternalError::Network(detail) => utter(detail),
        ExternalError::Cancelled => "Se canceló la petición.".to_string(),
        ExternalError::Adapter(error) => format!("{error}."),
    }
}

fn utter_install_detail(detail: &str, adapters_dir: &std::path::Path) -> String {
    let mut text = detail.trim().to_string();
    let internal = adapters_dir.to_string_lossy().into_owned();
    if !internal.is_empty() {
        text = text.replace(internal.as_str(), "la carpeta de adaptadores");
    }
    // Home dirs and tmp staging names are ours, never the user's: keep the words, drop the rest.
    if text.contains("atic-play") || text.contains(".tmp-") {
        text = text.split_once(" (").map(|(head, _)| head.to_string()).unwrap_or(text);
    }
    if !text.ends_with(['.', '!', '?']) {
        text.push('.');
    }
    text
}

/// The sha256 as the consent dialog shows it: the first bytes, not the whole hash.
pub fn short_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}

/// Seconds since the epoch, as text, for `ExternalSettings::added_at`.
pub fn now_secs() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(String::new(), |elapsed| elapsed.as_secs().to_string())
}

// ---------------------------------------------------------------- status words

/// How a source is doing, for the sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceStatus {
    Checking,
    Connected,
    NeedsLogin,
    Unavailable,
    /// Listing folders (`total` 0) or reading files.
    Scanning { done: usize, total: usize },
}

impl SourceStatus {
    pub fn from_provider(status: play_provider::ProviderStatus) -> Self {
        use play_provider::ProviderStatus;
        match status {
            ProviderStatus::Connected => SourceStatus::Connected,
            ProviderStatus::SignedOut | ProviderStatus::Rejected => SourceStatus::NeedsLogin,
            ProviderStatus::Unavailable => SourceStatus::Unavailable,
        }
    }

    pub fn text(self) -> String {
        match self {
            SourceStatus::Checking => "Conectando…".into(),
            SourceStatus::Connected => "Conectado".into(),
            SourceStatus::NeedsLogin => "Falta iniciar sesión".into(),
            SourceStatus::Unavailable => "No disponible".into(),
            SourceStatus::Scanning { total: 0, .. } => "Buscando archivos…".into(),
            SourceStatus::Scanning { done, total } => format!("Escaneando {done} de {total}"),
        }
    }
}

/// The first folder name is not enough to tell two folders apart, so the sheet shows the path;
/// this one shortens a long path from the left.
pub fn short_path(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars {
        return path.to_string();
    }
    let tail: String = path.chars().skip(count - (max_chars - 1)).collect();
    format!("…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subsonic(id: &str, name: &str) -> SourceConfig {
        SourceConfig {
            id: id.into(),
            name: name.into(),
            settings: SourceSettings::Subsonic(SubsonicSettings {
                base_url: "https://musica.example.org".into(),
                username: "ana".into(),
                ..SubsonicSettings::default()
            }),
        }
    }

    fn local(id: &str, folders: &[&str]) -> SourceConfig {
        SourceConfig {
            id: id.into(),
            name: "Biblioteca local".into(),
            settings: SourceSettings::Local(LocalSettings { folders: folders.iter().map(|f| f.to_string()).collect() }),
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    // ------------------------------------------------------------ ids

    #[test]
    fn a_name_becomes_a_valid_provider_id() {
        assert_eq!(slug("Mi Navidrome"), "mi-navidrome");
        assert_eq!(slug("  Música de casa!  "), "musica-de-casa");
        assert_eq!(slug("Año Ñandú"), "ano-nandu");
        assert_eq!(slug("a___b"), "a-b");
        assert_eq!(slug("日本語"), "fuente", "nothing usable gives the generic id");
        assert_eq!(slug(""), "fuente");
        assert_eq!(slug("-"), "fuente");
        for name in ["Mi Navidrome", "Música de casa!", "x".repeat(80).as_str(), "¿¿¿", "UPPER case"] {
            let id = slug(name);
            assert!(is_valid_provider_id(&id), "{name:?} -> {id:?}");
            assert!(id.chars().count() <= MAX_ID_LEN);
            assert!(!id.starts_with('-') && !id.ends_with('-'), "{id}");
        }
    }

    #[test]
    fn ids_are_unique_and_never_the_ones_of_the_app() {
        let mut taken: Vec<String> = Vec::new();
        for _ in 0..4 {
            let id = unique_id("Mi Navidrome", &taken);
            assert!(!taken.contains(&id));
            taken.push(id);
        }
        assert_eq!(taken, ["mi-navidrome", "mi-navidrome-2", "mi-navidrome-3", "mi-navidrome-4"]);
        // The ids of the built-in providers are reserved even when nobody took them.
        assert_eq!(unique_id("YouTube", &[]), "youtube");
        assert_eq!(unique_id("ytm", &[]), "ytm-2");
        assert_eq!(unique_id("Fake", &[]), "fake-2");
        // A long name that collides keeps the id inside the limit of the hub.
        let long = "x".repeat(60);
        let first = unique_id(&long, &[]);
        let second = unique_id(&long, std::slice::from_ref(&first));
        assert_ne!(first, second);
        assert!(is_valid_provider_id(&second));
    }

    // ------------------------------------------------------------ order and caps

    #[test]
    fn the_order_lists_what_it_knows_first_and_the_rest_as_they_come() {
        let known = strings(&["ytm", "casa", "local"]);
        let mut prefs = Prefs::default();
        assert_eq!(effective_order(&prefs, &known), ["ytm", "casa", "local"]);
        prefs.audio.order = strings(&["local", "viejo", "local", "ytm"]);
        assert_eq!(effective_order(&prefs, &known), ["local", "ytm", "casa"]);
    }

    #[test]
    fn a_source_moves_one_place_and_the_ends_stay_put() {
        let known = strings(&["ytm", "casa", "local"]);
        let mut prefs = Prefs::default();
        assert!(move_source(&mut prefs, &known, "local", true));
        assert_eq!(prefs.audio.order, ["ytm", "local", "casa"]);
        assert!(move_source(&mut prefs, &known, "local", true));
        assert_eq!(prefs.audio.order, ["local", "ytm", "casa"]);
        let before = prefs.audio.order.clone();
        assert!(!move_source(&mut prefs, &known, "local", true), "already first");
        assert!(!move_source(&mut prefs, &known, "casa", false), "already last");
        assert!(!move_source(&mut prefs, &known, "nadie", true));
        assert_eq!(prefs.audio.order, before);
        assert!(move_source(&mut prefs, &known, "local", false));
        assert_eq!(prefs.audio.order, ["ytm", "local", "casa"]);
    }

    #[test]
    fn caps_and_switches_are_kept_per_provider_in_the_prefs() {
        let mut prefs = Prefs::default();
        assert!(is_enabled(&prefs, "casa"));
        assert_eq!(max_quality(&prefs, "casa"), Quality::HiRes);
        set_max_quality(&mut prefs, "casa", KIND_SUBSONIC, Quality::High);
        set_enabled(&mut prefs, "casa", KIND_SUBSONIC, false);
        set_max_quality(&mut prefs, "ytm", YTM_KIND, Quality::Normal);
        assert_eq!(prefs.providers.len(), 2);
        assert!(!is_enabled(&prefs, "casa"));
        assert_eq!(max_quality(&prefs, "casa"), Quality::High);
        assert_eq!(prefs.config("casa").unwrap().kind, KIND_SUBSONIC);
        // The cap reaches the planner: the resolver never asks for more than it.
        assert_eq!(max_quality(&prefs, "ytm"), Quality::Normal);
        forget(&mut prefs, "casa");
        assert!(prefs.config("casa").is_none());
        assert!(is_enabled(&prefs, "casa"));
    }

    #[test]
    fn forgetting_a_source_also_leaves_the_order() {
        let mut prefs = Prefs::default();
        prefs.audio.order = strings(&["casa", "ytm"]);
        set_enabled(&mut prefs, "casa", KIND_SUBSONIC, true);
        forget(&mut prefs, "casa");
        assert_eq!(prefs.audio.order, ["ytm"]);
    }

    #[test]
    fn the_cap_segments_round_trip() {
        for (index, quality) in CAP_CHOICES.into_iter().enumerate() {
            assert_eq!(cap_index(quality), index);
            assert_eq!(cap_from_index(index), quality);
        }
        assert_eq!(cap_index(Quality::Low), 0);
        assert_eq!(cap_from_index(99), Quality::HiRes);
    }

    #[test]
    fn the_data_saver_cap_segments_round_trip() {
        for (index, quality) in SAVER_CHOICES.into_iter().enumerate() {
            assert_eq!(saver_index(quality), index);
            assert_eq!(saver_from_index(index), quality);
        }
        // A cap nobody can pick from the segments shows as the default one.
        assert_eq!(saver_index(Quality::HiRes), 1);
        assert_eq!(saver_from_index(9), Quality::Normal);
    }

    #[test]
    fn the_rows_follow_the_order_and_youtube_cannot_be_removed() {
        let sources = vec![subsonic("casa", "Casa"), local("local", &["/m"])];
        let mut prefs = Prefs::default();
        let names = |rows: &[SourceRow]| rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
        let listed = rows(&prefs, &sources);
        assert_eq!(names(&listed), ["ytm", "casa", "local"]);
        assert!(listed[0].built_in && !listed[1].built_in);
        set_enabled(&mut prefs, "casa", KIND_SUBSONIC, false);
        prefs.audio.order = strings(&["local", "ytm", "casa", "fantasma"]);
        let listed = rows(&prefs, &sources);
        assert_eq!(names(&listed), ["local", "ytm", "casa"]);
        assert!(!listed[2].enabled);
        // A source that is in the order but not in the list does not show.
        assert_eq!(listed.len(), 3);
    }

    // ------------------------------------------------------------ what is kept

    #[test]
    fn sources_and_prefs_round_trip_through_json_without_any_secret() {
        let sources = vec![subsonic("casa", "Casa"), local("local", &["/musica", "D:\\Musica"])];
        let mut prefs = Prefs::default();
        set_max_quality(&mut prefs, "casa", KIND_SUBSONIC, Quality::Lossless);
        let json = serde_json::to_value(&sources).unwrap();
        assert_eq!(json[0]["kind"], "subsonic");
        assert_eq!(json[0]["auth"], "password");
        assert_eq!(json[1]["kind"], "local");
        assert_eq!(parse_list(&json), sources);
        let again: Vec<SourceConfig> = serde_json::from_value(json).unwrap();
        assert_eq!(again, sources);
    }

    #[test]
    fn a_secret_is_never_serialized_or_printed() {
        let form = SubsonicForm {
            name: "Casa".into(),
            url: "musica.example.org".into(),
            username: "ana".into(),
            secret: "S3CRET-hunter2".into(),
            ..SubsonicForm::default()
        };
        let source = SourceConfig {
            id: "casa".into(),
            name: display_name(&form),
            settings: SourceSettings::Subsonic(subsonic_settings(&form)),
        };
        let json = serde_json::to_string(&vec![source.clone()]).unwrap();
        assert!(!json.contains("S3CRET"), "{json}");
        assert!(!format!("{source:?}").contains("S3CRET"));
        assert!(!format!("{form:?}").contains("S3CRET"));
        let config = subsonic_config(&subsonic_settings(&form), &form.secret);
        assert!(!format!("{config:?}").contains("S3CRET"));
    }

    #[test]
    fn damaged_or_unusable_sources_only_lose_themselves() {
        let value = serde_json::json!([
            {"id": "casa", "kind": "subsonic", "name": "Casa", "base_url": "https://m.example", "username": "ana"},
            {"id": "casa", "kind": "subsonic", "name": "Repetida"},
            {"id": "Mal Id", "kind": "local"},
            {"id": "ytm", "kind": "local"},
            {"id": "futuro", "kind": "plex"},
            7,
            {"kind": "local"},
            {"id": "disco", "kind": "local", "folders": ["/m", 5]},
            {"id": "sin-nombre", "kind": "local", "folders": ["/m"]}
        ]);
        let list = parse_list(&value);
        let ids: Vec<&str> = list.iter().map(|source| source.id.as_str()).collect();
        // The one with a folder list that has a number in it is damaged, the rest of the list reads.
        assert_eq!(ids, ["casa", "sin-nombre"]);
        assert_eq!(list[1].name, "sin-nombre", "a source with no name shows its id");
        assert_eq!(parse_list(&serde_json::json!("roto")), Vec::<SourceConfig>::new());
    }

    #[test]
    fn missing_fields_of_a_subsonic_source_take_their_defaults() {
        let value = serde_json::json!([{"id": "casa", "kind": "subsonic", "base_url": "https://m.example"}]);
        let SourceSettings::Subsonic(settings) = &parse_list(&value)[0].settings else {
            panic!("not subsonic");
        };
        assert_eq!(settings.auth, AuthKind::Password);
        assert!(!settings.allow_invalid_certs);
        assert_eq!(settings.replay_gain, GainChoice::Track);
        assert_eq!(settings.username, "");
    }

    // ------------------------------------------------------------ the form

    fn form(url: &str, user: &str, secret: &str) -> SubsonicForm {
        SubsonicForm { url: url.into(), username: user.into(), secret: secret.into(), ..SubsonicForm::default() }
    }

    #[test]
    fn urls_are_checked_and_cleaned() {
        assert_eq!(normalize_url("https://demo.navidrome.org").unwrap(), "https://demo.navidrome.org");
        assert_eq!(normalize_url("  demo.navidrome.org/ ").unwrap(), "https://demo.navidrome.org");
        assert_eq!(normalize_url("HTTP://nas:4533/music/").unwrap(), "http://nas:4533/music");
        assert!(normalize_url("").is_err());
        assert!(normalize_url("   ").is_err());
        assert!(normalize_url("ftp://x").is_err());
        assert!(normalize_url("https://").is_err());
        assert!(normalize_url("https://ana:clave@host").is_err());
        assert!(normalize_url("mi servidor").is_err());
        // The message never echoes what was typed, so a password pasted in the address stays out.
        assert!(!normalize_url("https://ana:clave@host").unwrap_err().contains("clave"));
    }

    #[test]
    fn the_form_needs_an_address_a_user_and_a_secret() {
        assert!(validate(&form("https://m.example", "ana", "clave"), false).is_empty());
        let empty = validate(&form("", "", ""), false);
        assert!(empty.url.is_some() && empty.username.is_some() && empty.secret.is_some());
        assert_eq!(validate(&form("https://m.example", "  ", "clave"), false).username, Some("Escribe tu usuario"));
        assert_eq!(validate(&form("https://m.example", "ana", " "), false).secret, Some("Escribe tu contraseña"));
        // Editing a server whose secret is saved: an empty field keeps it.
        assert!(validate(&form("https://m.example", "ana", ""), true).is_empty());
    }

    #[test]
    fn an_api_key_needs_no_user() {
        let mut with_key = form("https://m.example", "", "clave-api");
        with_key.auth = AuthKind::ApiKey;
        assert!(validate(&with_key, false).is_empty());
        with_key.secret.clear();
        assert_eq!(validate(&with_key, false).secret, Some("Escribe la clave de API"));
    }

    #[test]
    fn the_name_falls_back_to_the_host() {
        assert_eq!(display_name(&SubsonicForm { name: " Casa ".into(), ..form("https://m.example", "a", "b") }), "Casa");
        assert_eq!(display_name(&form("https://demo.navidrome.org/app/", "a", "b")), "demo.navidrome.org");
        assert_eq!(display_name(&form("", "a", "b")), "Servidor");
    }

    #[test]
    fn the_adapter_config_comes_from_the_fields_and_the_secret() {
        let mut fields = form("demo.navidrome.org/", " demo ", "demo");
        fields.allow_invalid_certs = true;
        fields.replay_gain = GainChoice::Album;
        let settings = subsonic_settings(&fields);
        assert_eq!(settings.base_url, "https://demo.navidrome.org");
        assert_eq!(settings.username, "demo");
        let config = subsonic_config(&settings, "demo");
        assert_eq!(config.base_url, "https://demo.navidrome.org");
        assert_eq!(config.username, "demo");
        assert_eq!(config.auth, Auth::Password("demo".into()));
        assert!(config.allow_invalid_certs);
        assert_eq!(config.replay_gain, ReplayGainMode::Album);
        assert!(!config.allow_transcoding, "transcoded streams cannot seek: off unless asked");

        let key = SubsonicSettings { auth: AuthKind::ApiKey, ..settings };
        assert_eq!(subsonic_config(&key, "k").auth, Auth::ApiKey("k".into()));
    }

    // ------------------------------------------------------------ words

    #[test]
    fn statuses_read_in_spanish() {
        use play_provider::ProviderStatus;
        assert_eq!(SourceStatus::from_provider(ProviderStatus::Connected).text(), "Conectado");
        assert_eq!(SourceStatus::from_provider(ProviderStatus::SignedOut).text(), "Falta iniciar sesión");
        assert_eq!(SourceStatus::from_provider(ProviderStatus::Rejected).text(), "Falta iniciar sesión");
        assert_eq!(SourceStatus::from_provider(ProviderStatus::Unavailable).text(), "No disponible");
        assert_eq!(SourceStatus::Scanning { done: 120, total: 3400 }.text(), "Escaneando 120 de 3400");
        assert_eq!(SourceStatus::Scanning { done: 0, total: 0 }.text(), "Buscando archivos…");
    }

    #[test]
    fn long_paths_are_cut_from_the_left() {
        assert_eq!(short_path("/Users/ana/Música", 40), "/Users/ana/Música");
        let cut = short_path("/Users/ana/Música/Rock/Los Prisioneros", 16);
        assert_eq!(cut.chars().count(), 16);
        assert!(cut.starts_with('…') && cut.ends_with("Prisioneros"));
    }

    #[test]
    fn the_gain_choice_maps_to_both_adapters() {
        assert_eq!(GainChoice::Track.subsonic(), ReplayGainMode::Track);
        assert_eq!(GainChoice::Album.subsonic(), ReplayGainMode::Album);
        assert_eq!(GainChoice::Track.local(), play_local::GainMode::Track);
        assert_eq!(GainChoice::Album.local(), play_local::GainMode::Album);
    }

    // ------------------------------------------------------------ jellyfin

    fn jellyfin(id: &str, name: &str) -> SourceConfig {
        SourceConfig {
            id: id.into(),
            name: name.into(),
            settings: SourceSettings::Jellyfin(JellyfinSettings {
                base_url: "https://jelly.example.org".into(),
                username: "ana".into(),
                ..JellyfinSettings::default()
            }),
        }
    }

    fn jellyform(url: &str, user: &str, secret: &str) -> JellyfinForm {
        JellyfinForm { url: url.into(), username: user.into(), secret: secret.into(), ..JellyfinForm::default() }
    }

    #[test]
    fn the_jellyfin_form_needs_an_address_a_user_and_a_secret() {
        assert!(validate_jellyfin(&jellyform("https://j.example", "ana", "clave"), false).is_empty());
        let empty = validate_jellyfin(&jellyform("", "", ""), false);
        assert!(empty.url.is_some() && empty.username.is_some());
        // A home server may have a user without a password: empty is allowed and the server
        // itself says whether it works.
        assert!(validate_jellyfin(&jellyform("https://j.example", "ana", ""), false).is_empty());
        // An API key, instead, is always needed.
        let mut with_key = jellyform("https://j.example", "", "clave-api");
        with_key.auth = AuthKind::ApiKey;
        assert_eq!(validate_jellyfin(&with_key, false).username, Some("Escribe tu usuario"));
        with_key.username = "ana".into();
        with_key.secret.clear();
        assert_eq!(validate_jellyfin(&with_key, false).secret, Some("Escribe la clave de API"));
        // Editing a server whose secret is saved: an empty field keeps it.
        assert!(validate_jellyfin(&jellyform("https://j.example", "ana", ""), true).is_empty());
    }

    #[test]
    fn the_jellyfin_name_falls_back_to_the_host() {
        assert_eq!(jellyfin_display_name(&JellyfinForm { name: " Casa ".into(), ..jellyform("https://j.example", "a", "b") }), "Casa");
        assert_eq!(jellyfin_display_name(&jellyform("https://demo.jellyfin.org/stable/", "demo", "")), "demo.jellyfin.org");
        assert_eq!(jellyfin_display_name(&jellyform("", "a", "b")), "Servidor");
    }

    #[test]
    fn the_jellyfin_adapter_config_comes_from_the_fields_and_the_secret() {
        let mut fields = jellyform("jelly.example.org/sub", " demo ", "S3CRET-xyz");
        fields.allow_invalid_certs = true;
        let kept = jellyfin_settings(&fields);
        assert_eq!(kept.base_url, "https://jelly.example.org/sub", "the subpath is kept");
        assert_eq!(kept.username, "demo");
        let config = jellyfin_config("casa", &kept, "S3CRET-xyz");
        assert_eq!(config.base_url, "https://jelly.example.org/sub");
        assert_eq!(config.username, "demo");
        assert!(config.allow_invalid_certs);
        assert_eq!(config.device_name, "Atic Play");
        assert!(config.device_id.contains("casa"), "stable per source: {}", config.device_id);
        assert_eq!(jellyfin_config("casa", &kept, "S3CRET-xyz").device_id, config.device_id);
        // The secret never reaches the file or the debug text.
        let source = SourceConfig { id: "casa".into(), name: jellyfin_display_name(&fields), settings: SourceSettings::Jellyfin(kept) };
        let json = serde_json::to_string(&vec![source.clone()]).unwrap();
        assert!(!json.contains("S3CRET"), "{json}");
        assert!(!format!("{source:?}").contains("S3CRET"));
        assert!(!format!("{:?}", jellyform("u", "a", "S3CRET-x")).contains("S3CRET"));
        assert!(!format!("{config:?}").contains("S3CRET"));
    }

    // ------------------------------------------------------------ external adapters

    fn summary(id: &str) -> ExternalSummary {
        ExternalSummary { id: id.into(), name: "Demo".into(), version: "1.0".into(), ..ExternalSummary::default() }
    }

    #[test]
    fn the_external_state_follows_discovery_consent_and_supervisor() {
        assert_eq!(ExternalState::of(&summary("a")).text(), "Sin verificar");
        let mut approved = summary("a");
        approved.approved = true;
        assert_eq!(ExternalState::of(&approved).text(), "Aprobado");
        let mut active = approved.clone();
        active.active = true;
        active.running = true;
        assert_eq!(ExternalState::of(&active).text(), "Activo");
        let mut crashed = approved.clone();
        crashed.active = true;
        crashed.crashed = true;
        assert_eq!(ExternalState::of(&crashed).text(), "Caído");
        let mut disabled = approved.clone();
        disabled.disabled = true;
        assert_eq!(ExternalState::of(&disabled).text(), "Desactivado por fallos");
        // A changed hash wins over the approval: never start, ask again.
        let mut changed = approved.clone();
        changed.hash_changed = true;
        changed.active = true;
        changed.running = true;
        assert_eq!(ExternalState::of(&changed).text(), "Requiere aprobar de nuevo");
        // A broken manifest wins over everything and says why.
        let mut broken = active.clone();
        broken.problem = Some("el ejecutable del adaptador no existe".into());
        assert!(ExternalState::of(&broken).text().starts_with("Manifiesto inválido:"));
    }

    #[test]
    fn only_an_approved_consent_start_an_adapter() {
        let mut approved = summary("a");
        approved.approved = true;
        assert!(may_start_adapter(&approved));
        let mut changed = approved.clone();
        changed.hash_changed = true;
        assert!(!may_start_adapter(&changed));
        assert!(!may_start_adapter(&summary("a")), "never approved");
        let mut broken = approved.clone();
        broken.problem = Some("el providerId no coincide con su carpeta".into());
        assert!(!may_start_adapter(&broken));
        let mut disabled = approved.clone();
        disabled.disabled = true;
        assert!(may_start_adapter(&disabled), "reactivation is decided by the supervisor, not the rule");
        assert_eq!(short_hash(&"e".repeat(64)), "e".repeat(12));
    }

    #[test]
    fn jellyfin_and_external_sources_round_trip_without_any_secret() {
        let sources = vec![
            jellyfin("jelly", "Jelly"),
            SourceConfig {
                id: "demo".into(),
                name: "Demo".into(),
                settings: SourceSettings::External(ExternalSettings { added_at: "1700000000".into() }),
            },
            local("local", &["/m"]),
        ];
        let json = serde_json::to_value(&sources).unwrap();
        assert_eq!(json[0]["kind"], "jellyfin");
        assert_eq!(json[1]["kind"], "external");
        assert_eq!(parse_list(&json), sources);
        // Damaged or future entries only lose themselves.
        let value = serde_json::json!([
            {"id": "jelly", "kind": "jellyfin", "name": "J", "base_url": "https://j.example", "username": "ana"},
            {"id": "demo", "kind": "external", "added_at": "ayer"},
            {"id": "futuro", "kind": "holograma"},
            7,
        ]);
        let list = parse_list(&value);
        let ids: Vec<&str> = list.iter().map(|source| source.id.as_str()).collect();
        assert_eq!(ids, ["jelly", "demo"]);
    }

    #[test]
    fn the_file_never_holds_an_external_secret_either() {
        let json = serde_json::to_vec_pretty(&vec![jellyfin("jelly", "J")]).unwrap();
        let text = String::from_utf8(json).unwrap();
        // The auth *kind* ("password") is kept, but no secret value or secret field is.
        assert!(!text.to_lowercase().contains("S3CRET"));
        for key in ["secret", "token", "passwd", "api_key", "apikey"] {
            assert!(!text.to_lowercase().contains(&format!("\"{key}\"")), "{text}");
        }
    }

    // ------------------------------------------------------------ the own-library imports

    #[test]
    fn import_states_read_in_spanish() {
        assert_eq!(
            ImportBusy::Connecting.progress_text(),
            "Esperando tu autorización en el navegador…"
        );
        assert_eq!(
            ImportBusy::Importing { done: 2, total: 9 }.progress_text(),
            "Copiando playlists 2 de 9…"
        );
        assert_eq!(ImportBusy::Importing { done: 0, total: 0 }.progress_text(), "Copiando tu biblioteca…");
        assert_eq!(
            ImportBusy::Enriching { done: 3, total: 40 }.progress_text(),
            "Completando ISRC 3 de 40…"
        );
        assert_eq!(ImportBusy::Enriching { done: 0, total: 0 }.progress_text(), "Completando ISRC…");
        assert_eq!(ImportBusy::default(), ImportBusy::Connecting);
    }

    #[test]
    fn a_pasted_tidal_url_only_counts_with_the_right_state() {
        let code = tidal_code_from_pasted("https://mi.app/ya?code=code-1&state=state-1", "state-1").unwrap();
        assert_eq!(code, "code-1");
        // A denial is a cancellation, not a code.
        assert_eq!(
            tidal_code_from_pasted("https://mi.app/ya?error=access_denied&state=s", "s"),
            Err("Se canceló la autorización en Tidal")
        );
        // A wrong state, a missing code or an empty address never counts.
        for url in [
            "https://mi.app/ya?code=c&state=other",
            "https://mi.app/ya?state=s",
            "https://mi.app/ya",
            "",
        ] {
            assert_eq!(
                tidal_code_from_pasted(url, "expected"),
                Err("Esa dirección no trae un código válido"),
                "{url}"
            );
        }
    }

    #[test]
    fn the_sandbox_state_reads_in_one_line() {
        use play_external::SandboxMode;
        assert_eq!(sandbox_line(true, SandboxMode::Auto), "Sandbox de macOS: activado.");
        assert_eq!(
            sandbox_line(true, SandboxMode::Off),
            "Sin sandbox: el adaptador podrá leer tus archivos."
        );
        assert_eq!(
            sandbox_line(false, SandboxMode::Auto),
            "Sandbox no disponible en este sistema."
        );
        assert_eq!(sandbox_line(false, SandboxMode::Off), "Sandbox no disponible en este sistema.");
    }

    #[test]
    fn install_errors_say_what_to_do_without_internal_paths() {
        use std::path::Path;
        let dir = Path::new("/Users/ana/Library/Application Support/atic-play/providers");
        // What the user can fix is said as it is.
        let hash = install_error_text(
            &ExternalError::Invalid("el hash declarado no coincide con el ejecutable".into()),
            dir,
        );
        assert_eq!(hash, "el hash declarado no coincide con el ejecutable.");
        let installed = install_error_text(
            &ExternalError::Invalid(
                "ese adaptador ya está instalado (usa «sobrescribir» para reemplazarlo)".into(),
            ),
            dir,
        );
        assert!(installed.contains("ya está instalado"), "{installed}");
        // Internal paths never leak: the adapters folder and staging dirs are redacted or cut.
        let staging = format!(
            "no se pudo instalar el adaptador (Permission denied (os error 13) {}/.demo.tmp-1-2)",
            dir.display()
        );
        let text = install_error_text(&ExternalError::Invalid(staging), dir);
        assert!(!text.contains("ana") && !text.contains(".tmp-"), "{text}");
        assert!(text.contains("carpeta de adaptadores") || text.contains("no se pudo instalar"), "{text}");
        // A cancelled install reads as itself.
        assert_eq!(install_error_text(&ExternalError::Cancelled, dir), "Se canceló la petición.");
    }
}
