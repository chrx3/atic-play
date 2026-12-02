//! The Tidal API, read-only: the user's own collection and playlists.
//!
//! Endpoints (checked against the official OpenAPI specification `tidal-api-oas.json`,
//! version `2026.12.01.2`, served at `https://openapi.tidal.com/v2`):
//!
//! * `GET /userCollectionTracks/me/relationships/items?include=…` (liked tracks),
//!   `…/userCollectionAlbums/…`, `…/userCollectionArtists/…` and
//!   `…/userCollectionPlaylists/…`, all with scope `collection.read`;
//! * `GET /playlists?filter[owners.id]=me` with scope `playlists.read`, and
//!   `GET /playlists/{id}/relationships/items?include=…` for the items of one playlist;
//! * `GET /tracks?filter[isrc]=…&countryCode=…` for the ISRC lookup.
//!
//! Every document exchanged is JSON:API (`data`, `included`, `links.next` with an opaque
//! `page[cursor]`; see https://jsonapi.org). Collection sizes, when present, arrive as
//! `meta.total`. Only [`crate::auth::READ_SCOPES`] are needed. The access token travels in
//! the `Authorization` header; it never reaches logs, errors or `Debug`.
//!
//! What could not be verified against a live service is marked `[no verificado]` (the
//! developer portal is a single-page app that does not load without JavaScript): the exact
//! `include` paths each relationship endpoint accepts, and whether a playlist the user
//! does not own answers `403` or behaves as if it did not exist (`404`, which the
//! specification documents for inaccessible resources). The parser is tolerant to both.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use play_import::{ImportError, ImportedAlbum, ImportedArtist, ImportedTrack};

/// The public API; tests point it at a fake server with [`TidalClient::with_base`].
pub const API_BASE: &str = "https://openapi.tidal.com/v2";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;
/// How often a 429 is retried for the same url before giving up.
const MAX_RETRIES: u32 = 3;

/// Where the import is: stage names for [`Progress::stage`].
pub mod stage {
    pub const LIKED: &str = "liked";
    pub const PLAYLISTS: &str = "playlists";
    pub const ITEMS: &str = "items";
    pub const ALBUMS: &str = "albums";
    pub const ARTISTS: &str = "artists";
}

/// How far an import got, for the progress bar of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub stage: &'static str,
    pub done: usize,
    pub total: Option<usize>,
}

/// One playlist of the user, without its items yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistMeta {
    pub id: String,
    pub name: String,
}

/// The items of one playlist. `metadata_only` means the service refused the items (a
/// playlist that is not ours answers `403`, or behaves as if it did not exist with `404`):
/// the name is kept, the songs are not, and the import goes on instead of aborting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistItems {
    pub metadata_only: bool,
    pub tracks: Vec<ImportedTrack>,
}

/// A read-only view of one Tidal account.
pub struct TidalClient {
    agent: ureq::Agent,
    api_base: String,
    token: Mutex<String>,
    country: Mutex<Option<String>>,
}

impl TidalClient {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self::with_base(access_token, API_BASE)
    }

    /// Same client against another base url. Only the tests use it.
    pub fn with_base(access_token: impl Into<String>, base: impl Into<String>) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(concat!("atic-play-import/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            api_base: base.into(),
            token: Mutex::new(access_token.into()),
            country: Mutex::new(None),
        }
    }

    /// Replaces the bearer token (after a refresh), without rebuilding the client.
    pub fn set_token(&self, access_token: impl Into<String>) {
        *self.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = access_token.into();
    }

    /// ISO 3166-1 alpha-2 country code sent as `countryCode` (catalogue and catalogue
    /// filters are country-scoped in the specification).
    pub fn set_country(&self, country: Option<impl Into<String>>) {
        *self.country.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            country.map(|country| country.into());
    }

    fn country(&self) -> Option<String> {
        self.country.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn country_query(&self) -> String {
        match self.country() {
            Some(country) if !country.trim().is_empty() => format!("&countryCode={}", encode(country.trim())),
            _ => String::new(),
        }
    }

    /// The user's liked tracks (`userCollectionTracks/me`), with progress and cancellation.
    pub fn liked_tracks(
        &self,
        cancel: &AtomicBool,
        on_progress: &dyn Fn(Progress),
    ) -> Result<Vec<ImportedTrack>, ImportError> {
        check_cancelled(cancel)?;
        let url = format!(
            "{}/userCollectionTracks/me/relationships/items?include=items,items.artists,items.albums{}",
            self.api_base,
            self.country_query()
        );
        let page = self.get_all(&url, cancel)?;
        let mut tracks = Vec::with_capacity(page.items.len());
        for (kind, id) in &page.items {
            check_cancelled(cancel)?;
            if kind != "tracks" {
                continue;
            }
            if let Some(track) = track_of(&page, "tracks", id) {
                tracks.push(track);
            }
        }
        on_progress(Progress { stage: stage::LIKED, done: tracks.len(), total: page.total });
        Ok(tracks)
    }

    /// The user's saved albums (`userCollectionAlbums/me`), with progress and cancellation.
    pub fn saved_albums(
        &self,
        cancel: &AtomicBool,
        on_progress: &dyn Fn(Progress),
    ) -> Result<Vec<ImportedAlbum>, ImportError> {
        check_cancelled(cancel)?;
        let url = format!(
            "{}/userCollectionAlbums/me/relationships/items?include=items,items.artists{}",
            self.api_base,
            self.country_query()
        );
        let page = self.get_all(&url, cancel)?;
        let mut albums = Vec::new();
        for (kind, id) in &page.items {
            check_cancelled(cancel)?;
            if kind != "albums" {
                continue;
            }
            if let Some(album) = album_of(&page, id) {
                albums.push(album);
            }
        }
        on_progress(Progress { stage: stage::ALBUMS, done: albums.len(), total: page.total });
        Ok(albums)
    }

    /// The user's followed artists (`userCollectionArtists/me`), with progress and cancellation.
    pub fn followed_artists(
        &self,
        cancel: &AtomicBool,
        on_progress: &dyn Fn(Progress),
    ) -> Result<Vec<ImportedArtist>, ImportError> {
        check_cancelled(cancel)?;
        let url = format!("{}/userCollectionArtists/me/relationships/items?include=items", self.api_base);
        let page = self.get_all(&url, cancel)?;
        let mut artists = Vec::new();
        for (kind, id) in &page.items {
            check_cancelled(cancel)?;
            if kind != "artists" {
                continue;
            }
            if let Some(artist) = artist_of(&page, id) {
                artists.push(artist);
            }
        }
        on_progress(Progress { stage: stage::ARTISTS, done: artists.len(), total: page.total });
        Ok(artists)
    }

    /// The user's playlists (`GET /playlists?filter[owners.id]=me`), without items.
    pub fn playlists(&self, cancel: &AtomicBool) -> Result<Vec<PlaylistMeta>, ImportError> {
        check_cancelled(cancel)?;
        let url =
            format!("{}/playlists?filter[owners.id]=me{}&include=owners", self.api_base, self.country_query());
        let page = self.get_all(&url, cancel)?;
        let mut playlists = Vec::with_capacity(page.items.len());
        for (kind, id) in &page.items {
            check_cancelled(cancel)?;
            if kind != "playlists" {
                continue;
            }
            let Some(resource) = page.find(kind, id) else { continue };
            let name = attribute_str(resource, "name")
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "Sin nombre".into());
            playlists.push(PlaylistMeta { id: id.clone(), name });
        }
        Ok(playlists)
    }

    /// The track items of one playlist. A refused playlist (foreign or collaborative
    /// without access) keeps its metadata instead of aborting the import.
    pub fn playlist_items(
        &self,
        playlist_id: &str,
        cancel: &AtomicBool,
    ) -> Result<PlaylistItems, ImportError> {
        check_cancelled(cancel)?;
        let url = format!(
            "{}/playlists/{}/relationships/items?include=items,items.tracks:artists,items.tracks:albums{}",
            self.api_base,
            encode(playlist_id),
            self.country_query()
        );
        let page = match self.get_all(&url, cancel) {
            Ok(page) => page,
            // Not ours: the name is still worth keeping.
            Err(ImportError::Forbidden(_)) => {
                return Ok(PlaylistItems { metadata_only: true, tracks: Vec::new() });
            }
            Err(error) => return Err(error),
        };
        let mut tracks = Vec::with_capacity(page.items.len());
        for (kind, id) in &page.items {
            check_cancelled(cancel)?;
            // Playlist items mix tracks and videos; only tracks are imported.
            if kind != "tracks" {
                continue;
            }
            if let Some(track) = track_of(&page, "tracks", id) {
                tracks.push(track);
            }
        }
        Ok(PlaylistItems { metadata_only: false, tracks })
    }

    /// Tracks behind an ISRC (`GET /tracks?filter[isrc]=…`). When a single ISRC is given
    /// the specification supports pagination and several tracks may come back; with
    /// several ISRCs one track per code arrives without pagination.
    pub fn tracks_by_isrc(
        &self,
        isrc: &str,
        country: Option<&str>,
    ) -> Result<Vec<ImportedTrack>, ImportError> {
        Ok(self.tracks_with_tags_by_isrc(isrc, country)?.into_iter().map(|(track, _)| track).collect())
    }

    /// Like [`tracks_by_isrc`](Self::tracks_by_isrc), plus each track's `attributes.mediaTags`
    /// (empty when Tidal omits the field).
    pub(crate) fn tracks_with_tags_by_isrc(
        &self,
        isrc: &str,
        country: Option<&str>,
    ) -> Result<Vec<(ImportedTrack, Vec<String>)>, ImportError> {
        let code = normalize_isrc(isrc);
        if code.is_empty() {
            return Err(ImportError::Config("el ISRC está vacío".into()));
        }
        let mut url = format!("{}/tracks?filter[isrc]={}&include=albums,artists", self.api_base, encode(&code));
        if let Some(country) = country.map(str::trim).filter(|country| !country.is_empty()) {
            url.push_str(&format!("&countryCode={}", encode(country)));
        } else if let Some(default) = self.country()
            && !default.trim().is_empty() {
                url.push_str(&format!("&countryCode={}", encode(default.trim())));
            }
        let cancel = AtomicBool::new(false);
        let page = self.get_all(&url, &cancel)?;
        let mut tracks = Vec::with_capacity(page.items.len());
        for (kind, id) in &page.items {
            if kind != "tracks" {
                continue;
            }
            if let Some(track) = track_of(&page, "tracks", id) {
                let tags = page.find("tracks", id).map(media_tags).unwrap_or_default();
                tracks.push((track, tags));
            }
        }
        Ok(tracks)
    }

    /// All linkage entries of a paged JSON:API document, following `links.next` with
    /// `page[cursor]` until it is absent. `meta.total` (when present) is carried along.
    fn get_all(&self, first_url: &str, cancel: &AtomicBool) -> Result<Page, ImportError> {
        let mut items = Vec::new();
        let mut included: HashMap<(String, String), serde_json::Value> = HashMap::new();
        let mut total: Option<usize> = None;
        let mut next: Option<String> = Some(first_url.to_string());
        while let Some(url) = next {
            check_cancelled(cancel)?;
            let document = self.get_json(&url)?;
            items.extend(linkage_items(&document));
            for resource in included_resources(&document) {
                if let (Some(kind), Some(id)) = (resource_type(&resource), resource_id(&resource)) {
                    included.entry((kind, id)).or_insert(resource);
                }
            }
            if total.is_none() {
                total = document
                    .get("meta")
                    .and_then(|meta| meta.get("total"))
                    .and_then(|total| total.as_u64())
                    .map(|total| total as usize);
            }
            next = next_link(&document).map(|link| self.resolve_link(&url, &link));
        }
        Ok(Page { items, included, total })
    }

    fn resolve_link(&self, current: &str, link: &str) -> String {
        if link.starts_with("http://") || link.starts_with("https://") {
            return link.to_string();
        }
        if let Some(root) = self.api_base.split("://").nth(1).and_then(|rest| rest.split('/').next())
            && link.starts_with('/')
        {
            let scheme = if self.api_base.starts_with("https://") { "https" } else { "http" };
            return format!("{scheme}://{root}{link}");
        }
        let _ = current;
        format!("{}{}", self.api_base, link)
    }

    fn get_json(&self, url: &str) -> Result<serde_json::Value, ImportError> {
        let mut retries = 0;
        loop {
            let authorization = self.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let mut response = self
                .agent
                .get(url)
                .header("Authorization", format!("Bearer {authorization}").as_str())
                .header("Accept", "application/vnd.api+json")
                .call()
                .map_err(transport_error)?;
            let status = response.status().as_u16();
            let body = response
                .body_mut()
                .with_config()
                .limit(MAX_BODY_BYTES)
                .read_to_string()
                .map_err(|_| ImportError::Network("se cortó la respuesta de Tidal".into()))?;
            match status {
                200..=299 => {
                    return serde_json::from_str(&body)
                        .map_err(|_| ImportError::Parse("la respuesta de Tidal no se entendió".into()));
                }
                401 => return Err(ImportError::Unauthorized),
                // Inaccessible resources behave as if they did not exist (404): both mean
                // "not ours to read", so both keep going as metadata-only upstream.
                403 | 404 => return Err(ImportError::Forbidden("Tidal no dejó ver esto".into())),
                429 => {
                    retries += 1;
                    if retries > MAX_RETRIES {
                        return Err(ImportError::RateLimited { retry_after_secs: retry_after_secs(&response) });
                    }
                    sleep_secs(retry_after_secs(&response), &AtomicBool::new(false));
                }
                500..=599 => {
                    return Err(ImportError::Unavailable("Tidal falló; intenta de nuevo".into()));
                }
                _ => return Err(ImportError::Parse("la respuesta de Tidal no se entendió".into())),
            }
        }
    }
}

impl std::fmt::Debug for TidalClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TidalClient")
            .field("api_base", &self.api_base)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// One walked collection: linkage in page order plus every related resource by type+id.
struct Page {
    items: Vec<(String, String)>,
    included: HashMap<(String, String), serde_json::Value>,
    total: Option<usize>,
}

impl Page {
    fn find(&self, kind: &str, id: &str) -> Option<&serde_json::Value> {
        self.included.get(&(kind.to_string(), id.to_string()))
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), ImportError> {
    if cancel.load(Ordering::Relaxed) { Err(ImportError::Cancelled) } else { Ok(()) }
}

fn sleep_secs(secs: u64, cancel: &AtomicBool) {
    let waited = std::time::Instant::now();
    let goal = Duration::from_secs(secs.min(60));
    while waited.elapsed() < goal {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The `data` linkage of a JSON:API document as `(type, id)` pairs. A single resource
/// object (instead of an array) is accepted too.
fn linkage_items(document: &serde_json::Value) -> Vec<(String, String)> {
    let data = document.get("data");
    let list: Vec<&serde_json::Value> = match data {
        Some(serde_json::Value::Array(items)) => items.iter().collect(),
        Some(single) if single.is_object() => vec![single],
        _ => Vec::new(),
    };
    list.into_iter()
        .filter_map(|entry| {
            let kind = resource_type(entry)?;
            let id = resource_id(entry)?;
            Some((kind, id))
        })
        .collect()
}

fn included_resources(document: &serde_json::Value) -> Vec<serde_json::Value> {
    // Related resources travel in `included`; some services also inline full resource
    // objects in `data`, so those are indexed as well when they carry attributes.
    let mut resources =
        document.get("included").and_then(|value| value.as_array()).cloned().unwrap_or_default();
    match document.get("data") {
        Some(serde_json::Value::Array(items)) => {
            resources.extend(items.iter().filter(|entry| entry.get("attributes").is_some()).cloned());
        }
        Some(single) if single.get("attributes").is_some() => resources.push(single.clone()),
        _ => {}
    }
    resources
}

fn resource_type(resource: &serde_json::Value) -> Option<String> {
    resource.get("type").and_then(|value| value.as_str()).map(str::to_string)
}

fn resource_id(resource: &serde_json::Value) -> Option<String> {
    resource.get("id").and_then(|value| value.as_str()).map(str::to_string)
        .or_else(|| resource.get("id").and_then(|value| value.as_u64()).map(|id| id.to_string()))
}

/// The next page of a JSON:API document (`links.next`), absent on the last page.
fn next_link(document: &serde_json::Value) -> Option<String> {
    document
        .get("links")
        .and_then(|links| links.get("next"))
        .and_then(|next| next.as_str().or_else(|| next.get("href").and_then(|href| href.as_str())))
        .map(str::to_string)
}

fn attribute_str(resource: &serde_json::Value, key: &str) -> Option<String> {
    resource.get("attributes").and_then(|attributes| attributes.get(key)).and_then(|value| value.as_str()).map(
        str::to_string,
    )
}

/// `attributes.mediaTags` of a track or album (`HIRES_LOSSLESS`, …): the audio formats Tidal
/// says exist for it. Values are kept as sent so unknown ones survive; empty when absent.
fn media_tags(resource: &serde_json::Value) -> Vec<String> {
    resource
        .get("attributes")
        .and_then(|attributes| attributes.get("mediaTags"))
        .and_then(|value| value.as_array())
        .map(|tags| tags.iter().filter_map(|tag| tag.as_str()).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The best quality Tidal advertises for a track, read from its `mediaTags`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Quality {
    /// Tags present, none of them lossless.
    Standard,
    /// CD quality or better (`LOSSLESS`).
    Lossless,
    /// 24-bit (`HIRES_LOSSLESS`).
    HiRes,
}

/// The best quality among `tags`, or `None` when there are no tags (Tidal redacts or omits
/// the field, so "unknown" must not read as "standard"). Matching ignores case; unknown tags
/// are ignored.
pub fn quality_from_tags(tags: &[String]) -> Option<Quality> {
    if tags.is_empty() {
        return None;
    }
    let has = |wanted: &str| tags.iter().any(|tag| tag.eq_ignore_ascii_case(wanted));
    Some(if has("HIRES_LOSSLESS") {
        Quality::HiRes
    } else if has("LOSSLESS") {
        Quality::Lossless
    } else {
        Quality::Standard
    })
}

/// Whether `tags` announce Dolby Atmos.
pub fn has_atmos(tags: &[String]) -> bool {
    tags.iter().any(|tag| tag.eq_ignore_ascii_case("DOLBY_ATMOS"))
}

/// One track of a walked collection: title, artists, album, length and ISRC come from the
/// track resource in `included` (or inlined in `data`), resolved by `(type, id)`.
///
/// Tolerances: the title falls back to `attributes.version` context (appended in
/// parentheses) instead of failing; a missing or null ISRC means `None`; artists and the
/// album are whatever linkage resolves to (possibly empty); entries without a title are
/// skipped.
fn track_of(page: &Page, kind: &str, id: &str) -> Option<ImportedTrack> {
    let resource = page.find(kind, id)?;
    let mut title = attribute_str(resource, "title").unwrap_or_default();
    if title.trim().is_empty() {
        return None;
    }
    title = title.trim().to_string();
    if let Some(version) = attribute_str(resource, "version").map(|version| version.trim().to_string()).filter(|v| !v.is_empty())
        && !title.contains(&version)
    {
        title = format!("{title} ({version})");
    }
    let artists = related_names(page, resource, "artists", "name");
    let album = related_first(page, resource, "albums").and_then(|album_id| {
        page.find("albums", &album_id).and_then(|album| attribute_str(album, "title"))
    }).map(|album| album.trim().to_string()).filter(|album| !album.is_empty());
    let duration_ms = resource
        .get("attributes")
        .and_then(|attributes| attributes.get("duration"))
        .and_then(|value| value.as_str())
        .and_then(parse_iso8601_duration);
    let isrc = resource
        .get("attributes")
        .and_then(|attributes| attributes.get("isrc"))
        .and_then(|value| value.as_str())
        .map(normalize_isrc)
        .filter(|isrc| !isrc.is_empty());
    Some(ImportedTrack {
        title,
        artists,
        album,
        duration_ms,
        isrc,
        mbid: None,
        source_uri: Some(format!("tidal:track:{id}")),
    })
}

fn album_of(page: &Page, id: &str) -> Option<ImportedAlbum> {
    let resource = page.find("albums", id)?;
    let title = attribute_str(resource, "title").unwrap_or_default();
    if title.trim().is_empty() {
        return None;
    }
    let artist = related_names(page, resource, "artists", "name").join(", ");
    Some(ImportedAlbum { id: id.to_string(), title: title.trim().to_string(), artist })
}

fn artist_of(page: &Page, id: &str) -> Option<ImportedArtist> {
    let resource = page.find("artists", id)?;
    let name = attribute_str(resource, "name").unwrap_or_default();
    if name.trim().is_empty() {
        return None;
    }
    Some(ImportedArtist { id: id.to_string(), name: name.trim().to_string() })
}

/// Names of every related resource (`artists` of a track, …) that resolves in `included`.
fn related_names(page: &Page, resource: &serde_json::Value, relationship: &str, field: &str) -> Vec<String> {
    related_ids(resource, relationship)
        .into_iter()
        .filter_map(|(kind, id)| page.find(&kind, &id))
        .filter_map(|related| attribute_str(related, field))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

fn related_first(page: &Page, resource: &serde_json::Value, relationship: &str) -> Option<String> {
    let ids = related_ids(resource, relationship);
    ids.into_iter().next().map(|(_, id)| id).filter(|id| page.find("albums", id).is_some())
}

fn related_ids(resource: &serde_json::Value, relationship: &str) -> Vec<(String, String)> {
    let data = resource.get("relationships").and_then(|rels| rels.get(relationship)).and_then(|rel| rel.get("data"));
    match data {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|entry| Some((resource_type(entry)?, resource_id(entry)?)))
            .collect(),
        Some(single) if single.is_object() => resource_type(single)
            .and_then(|kind| resource_id(single).map(|id| (kind, id)))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// An ISO-8601 duration (`PT3M45S`, the wire format the specification mandates for track
/// and playlist lengths) in milliseconds. Hours, minutes, seconds and day parts are
/// accepted; anything else is `None` instead of an error.
pub fn parse_iso8601_duration(raw: &str) -> Option<u64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    // Weeks are whole-week multiples (music lengths never use them, but accept them).
    if let Some(weeks) = text.strip_prefix('P').and_then(|rest| rest.strip_suffix('W')) {
        let weeks: u64 = weeks.parse().ok()?;
        return Some(weeks * 7 * 24 * 3600 * 1000);
    }
    let rest = text.strip_prefix('P')?;
    let (date, time) = match rest.split_once('T') {
        Some(parts) => parts,
        None => (rest, ""),
    };
    let mut millis: u64 = 0;
    if !date.is_empty() {
        millis += split_part(date, 'D')? * 24 * 3600 * 1000;
    }
    if time.is_empty() {
        return if millis > 0 { Some(millis) } else { None };
    }
    let mut rest = time;
    for unit in ['H', 'M', 'S'] {
        if let Some((before, after)) = rest.split_once(unit) {
            let amount: f64 = before.parse().ok()?;
            if amount < 0.0 {
                return None;
            }
            let factor = match unit {
                'H' => 3_600_000.0,
                'M' => 60_000.0,
                _ => 1000.0,
            };
            millis += (amount * factor).round() as u64;
            rest = after;
        }
    }
    if !rest.is_empty() {
        // Trailing garbage (or a bare number without a unit) is not a duration.
        return None;
    }
    if millis == 0 && !time.contains('0') {
        // "P" or "PT": no amount at all. An explicit "PT0S" still counts as zero.
        return None;
    }
    Some(millis)
}

/// Splits the leading `<number><unit>` of a date part (`3D` of `3D…`).
fn split_part(text: &str, unit: char) -> Option<u64> {
    let (number, rest) = text.split_once(unit)?;
    if !rest.is_empty() {
        return None;
    }
    number.parse().ok()
}

/// An ISRC the way services compare it: letters and digits only, upper case.
fn normalize_isrc(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric()).flat_map(|c| c.to_uppercase()).collect()
}

fn retry_after_secs(response: &ureq::http::Response<ureq::Body>) -> u64 {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(5)
}

/// A short, fixed description of a transport failure. The `ureq` text can carry the url
/// (and with it the token), so it is never used.
fn transport_error(error: ureq::Error) -> ImportError {
    use ureq::Error;
    let detail = match error {
        Error::Timeout(_) => return ImportError::Timeout,
        Error::HostNotFound => "no se encontró el servidor",
        Error::ConnectionFailed => "no se pudo conectar con el servidor",
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => "el servidor rechazó la conexión",
        Error::Io(_) => "se cortó la conexión con el servidor",
        Error::Tls(_) => "falló la conexión segura; revisa el certificado",
        Error::BadUri(_) | Error::Http(_) => "la dirección no es válida",
        other if other.to_string().to_ascii_lowercase().contains("certificate") => {
            "falló la conexión segura; revisa el certificado"
        }
        _ => "no se pudo hablar con el servicio",
    };
    log::debug!("tidal: request failed: {detail}");
    ImportError::Network(detail.into())
}

fn encode(value: &str) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const PATH: AsciiSet = CONTROLS.add(b' ').add(b'"').add(b'#').add(b'<').add(b'>').add(b'`').add(b'?')
        .add(b'{').add(b'}').add(b'/').add(b':').add(b';').add(b'=').add(b'&').add(b'$')
        .add(b'+').add(b',').add(b'@');
    utf8_percent_encode(value, &PATH).to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    // ------------------------------------------------------------ fake server

    /// Serves `expect` requests, then stops (with a backstop delay so a mismatch fails the
    /// test instead of hanging it). The handler gets the base url, the request target and the
    /// call number, and answers status, extra headers and body. Records paths and whether each
    /// call carried a bearer token (never the token itself).
    pub(crate) fn serve(
        expect: usize,
        handler: impl Fn(&str, &str, usize) -> (u16, Vec<(String, String)>, String) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>, Arc<StdMutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let worker = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut served = 0;
            while served < expect && std::time::Instant::now() < deadline {
                let (stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                let _ = stream.set_nonblocking(false);
                let mut stream = stream;
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            raw.extend_from_slice(&chunk[..read]);
                            if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let path = text.lines().next().unwrap_or_default().to_string();
                let authed = text.to_ascii_lowercase().contains("authorization: bearer ");
                recorded.lock().unwrap().push(format!("{path} authed={authed}"));
                let target = path.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, headers, body) = handler(&base_url_of(&listener), &target, served);
                let mut answer =
                    format!("HTTP/1.1 {status} X\r\nContent-Type: application/vnd.api+json\r\nContent-Length: {}\r\n", body.len());
                for (key, value) in headers {
                    answer.push_str(&format!("{key}: {value}\r\n"));
                }
                answer.push_str("Connection: close\r\n\r\n");
                answer.push_str(&body);
                let _ = stream.write_all(answer.as_bytes());
                served += 1;
            }
        });
        (base, worker, seen)
    }

    fn base_url_of(listener: &TcpListener) -> String {
        format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
    }

    fn json(status: u16, body: &str) -> (u16, Vec<(String, String)>, String) {
        (status, Vec::new(), body.to_string())
    }

    const LIKED_P1: &str = include_str!("../tests/fixtures/liked_p1.json");
    const LIKED_P2: &str = include_str!("../tests/fixtures/liked_p2.json");
    const PLAYLIST_ITEMS: &str = include_str!("../tests/fixtures/playlist_items.json");
    pub(crate) const TRACKS_ISRC: &str = include_str!("../tests/fixtures/tracks_isrc.json");

    // ------------------------------------------------------------ durations

    #[test]
    fn durations_follow_iso8601() {
        assert_eq!(parse_iso8601_duration("PT2M58S"), Some(178_000));
        assert_eq!(parse_iso8601_duration("PT4M26S"), Some(266_000));
        assert_eq!(parse_iso8601_duration("PT30M5S"), Some(1_805_000));
        assert_eq!(parse_iso8601_duration("PT1H2M3S"), Some(3_723_000));
        assert_eq!(parse_iso8601_duration("PT5M7S"), Some(307_000));
        assert_eq!(parse_iso8601_duration("PT0S"), Some(0));
        assert_eq!(parse_iso8601_duration("P1D"), Some(86_400_000));
        assert_eq!(parse_iso8601_duration("P1W"), Some(604_800_000));
        assert!(parse_iso8601_duration("").is_none());
        assert!(parse_iso8601_duration("4:26").is_none());
        assert!(parse_iso8601_duration("PT").is_none());
        assert!(parse_iso8601_duration("PT1X").is_none());
    }

    // ------------------------------------------------------------ liked tracks

    #[test]
    fn liked_tracks_follow_links_next_with_fixtures() {
        let (base, worker, seen) = serve(2, |_, target, _| {
            if target.contains("page") { json(200, LIKED_P2) } else { json(200, LIKED_P1) }
        });
        let client = TidalClient::with_base("token", &base);
        let cancel = AtomicBool::new(false);
        let totals = StdMutex::new(Vec::new());
        let tracks = client.liked_tracks(&cancel, &|progress| totals.lock().unwrap().push(progress.total)).unwrap();
        assert_eq!(tracks.len(), 3);
        // Page one: ISRC is normalized, artists and album resolve through `included`.
        assert_eq!(tracks[0].title, "Yellow");
        assert_eq!(tracks[0].artists, ["Coldplay"]);
        assert_eq!(tracks[0].album.as_deref(), Some("Parachutes"));
        assert_eq!(tracks[0].duration_ms, Some(266_000));
        assert_eq!(tracks[0].isrc.as_deref(), Some("GBAYE0000001"));
        assert_eq!(tracks[0].source_uri.as_deref(), Some("tidal:track:111"));
        assert_eq!(tracks[1].title, "Trouble");
        assert_eq!(tracks[1].isrc.as_deref(), Some("GBAYE0000002"));
        // Page two: no ISRC, two artists, no album. Still imported.
        assert_eq!(tracks[2].title, "Clocks");
        assert!(tracks[2].isrc.is_none());
        assert_eq!(tracks[2].artists, ["Coldplay", "Invitado"]);
        assert!(tracks[2].album.is_none());
        assert_eq!(tracks[2].duration_ms, Some(307_000));
        // `meta.total` of the first page is reported.
        assert!(totals.lock().unwrap().contains(&Some(3)), "{totals:?}");
        // Every call carried the bearer token.
        for call in seen.lock().unwrap().iter() {
            assert!(call.contains("authed=true"), "{call}");
        }
        worker.join().unwrap();
    }

    #[test]
    fn unauthorized_aborts_the_walk() {
        let (base, worker, _) =
            serve(1, |_, _, _| json(401, r#"{"errors":[{"status":"401","detail":"bad token"}]}"#));
        let client = TidalClient::with_base("token", &base);
        assert_eq!(
            client.liked_tracks(&AtomicBool::new(false), &|_| {}).unwrap_err(),
            ImportError::Unauthorized
        );
        worker.join().unwrap();
    }

    #[test]
    fn rate_limit_is_retried_then_given_up() {
        // Two 429 with Retry-After: 1, then success.
        let (base, worker, _) = serve(3, |_, _, call| {
            if call < 2 {
                (429, vec![("Retry-After".into(), "1".into())], r#"{"errors":[]}"#.into())
            } else {
                json(200, r#"{"data": [], "links": {}}"#)
            }
        });
        let client = TidalClient::with_base("token", &base);
        let tracks = client.liked_tracks(&AtomicBool::new(false), &|_| {}).unwrap();
        assert!(tracks.is_empty());
        worker.join().unwrap();

        // A fourth 429 in a row gives up with the header delay attached. The delay is
        // short on purpose: the fake server stops waiting after a few seconds.
        let (base, worker, _) = serve(4, |_, _, _| {
            (429, vec![("Retry-After".into(), "1".into())], r#"{"errors":[]}"#.into())
        });
        let client = TidalClient::with_base("token", &base);
        assert_eq!(
            client.liked_tracks(&AtomicBool::new(false), &|_| {}).unwrap_err(),
            ImportError::RateLimited { retry_after_secs: 1 }
        );
        worker.join().unwrap();
    }

    #[test]
    fn cancellation_stops_between_pages() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (base, worker, _) = serve(1, move |server, target, _| {
            flag.store(true, Ordering::Relaxed);
            let next = format!("{server}{target}&page%5Bcursor%5D=otra");
            json(200, &serde_json::json!({"data": [], "links": {"next": next}}).to_string())
        });
        let client = TidalClient::with_base("token", &base);
        assert_eq!(
            client.liked_tracks(&cancel, &|_| {}).unwrap_err(),
            ImportError::Cancelled
        );
        worker.join().unwrap();
    }

    // ------------------------------------------------------------ playlists

    #[test]
    fn playlist_items_skip_videos_and_keep_refused_ones() {
        let (base, worker, _) = serve(3, |_, target, _| {
            if target.contains("pl-ajena") {
                return json(403, r#"{"errors":[{"status":"403","detail":"forbidden"}]}"#);
            }
            if target.contains("pl-perdida") {
                // Inaccessible resources behave as if they did not exist.
                return json(404, r#"{"errors":[{"status":"404","detail":"not found"}]}"#);
            }
            json(200, PLAYLIST_ITEMS)
        });
        let client = TidalClient::with_base("token", &base);
        let items = client.playlist_items("pl-1", &AtomicBool::new(false)).unwrap();
        assert!(!items.metadata_only);
        // The video entry is not music: only the track stays.
        assert_eq!(items.tracks.len(), 1);
        assert_eq!(items.tracks[0].title, "Yellow");
        assert_eq!(items.tracks[0].isrc.as_deref(), Some("GBAYE0000001"));

        let refused = client.playlist_items("pl-ajena", &AtomicBool::new(false)).unwrap();
        assert!(refused.metadata_only);
        assert!(refused.tracks.is_empty());

        let missing = client.playlist_items("pl-perdida", &AtomicBool::new(false)).unwrap();
        assert!(missing.metadata_only);
        assert!(missing.tracks.is_empty());
        worker.join().unwrap();
    }

    // ------------------------------------------------------------ isrc filter

    #[test]
    fn tracks_by_isrc_sends_the_official_filter_and_country() {
        let (base, worker, seen) = serve(1, |_, _, _| json(200, TRACKS_ISRC));
        let client = TidalClient::with_base("token", &base);
        let tracks = client.tracks_by_isrc("gbaye-0000001", Some("CL")).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Yellow (Remastered)");
        assert_eq!(tracks[0].isrc.as_deref(), Some("GBAYE0000001"));
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].contains("filter[isrc]=GBAYE0000001"), "{}", calls[0]);
        assert!(calls[0].contains("countryCode=CL"), "{}", calls[0]);
        worker.join().unwrap();
    }

    #[test]
    fn quality_comes_from_media_tags() {
        let tags = |list: &[&str]| list.iter().map(|tag| tag.to_string()).collect::<Vec<_>>();
        assert_eq!(quality_from_tags(&tags(&["LOSSLESS", "HIRES_LOSSLESS"])), Some(Quality::HiRes));
        assert_eq!(quality_from_tags(&tags(&["lossless"])), Some(Quality::Lossless));
        assert_eq!(quality_from_tags(&tags(&["SONY_360RA"])), Some(Quality::Standard));
        assert_eq!(quality_from_tags(&[]), None);
        assert!(has_atmos(&tags(&["LOSSLESS", "DOLBY_ATMOS"])));
        assert!(!has_atmos(&tags(&["LOSSLESS"])));
    }

    #[test]
    fn empty_isrc_is_a_config_error() {
        let client = TidalClient::new("token");
        assert!(matches!(client.tracks_by_isrc(" - ", None), Err(ImportError::Config(_))));
    }

    // ------------------------------------------------------------ secrets

    #[test]
    fn client_hides_the_token_in_debug_and_errors() {
        let client = TidalClient::with_base("super-secreto-xyz", "http://127.0.0.1:9");
        let debug = format!("{client:?}");
        assert!(!debug.contains("super-secreto-xyz"));
        assert!(debug.contains("<redacted>"));
        // An unreachable server answers with a fixed label, never the url or the token.
        let error = client.liked_tracks(&AtomicBool::new(false), &|_| {}).unwrap_err();
        let text = format!("{error} {error:?}");
        assert!(!text.contains("super-secreto-xyz"));
        assert!(!text.contains("127.0.0.1"));
    }
}
