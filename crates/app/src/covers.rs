//! Album art: downloaded, decoded and cached in memory, plus the colour seed it gives the theme.
//!
//! Network and decoding happen on background threads with a small pool of downloads at a time;
//! when an image is ready the cache notifies its observers once per batch, which redraw with the
//! real cover instead of the placeholder.
//!
//! Two sizes are kept: a thumbnail for rows, the queue and the mini player ([`THUMB_PX`]), a
//! medium one for cards and grids ([`MEDIUM_PX`]) and the big art for headers and the playing
//! sheet ([`COVER_PX`]). The cache is an LRU bounded by bytes, so a long session cannot grow it
//! without limit.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Context, Hsla, RenderImage, hsla};
use image::imageops::FilterType;

/// Big art: headers and the playing sheet.
pub const COVER_PX: u32 = 440;
/// Middle art: cards in the carousels and grids, drawn at 160 px at most (144 px when round).
/// 256 px is 1.6x that, so a photo stays sharp on a 1x screen and only slightly soft on a 2x
/// retina one (which would want 320 px); the next step up would cost ~56 % more per cover.
pub const MEDIUM_PX: u32 = 256;
/// Small art: list rows, the queue and the mini player.
pub const THUMB_PX: u32 = 96;

/// How much decoded art stays in memory before the least recently used entry is dropped. Each
/// entry counts twice: its CPU pixels plus the copy GPUI uploads to the GPU atlas, so the
/// effective CPU budget is half of this (~64 MB). A medium cover counts ~512 KB and a big one
/// ~1.5 MB, so this is dozens of big covers and hundreds of medium ones.
const CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Hard cap on entries, for pages that ask for hundreds of covers.
const CACHE_ENTRIES: usize = 1200;
/// Art drawn this recently is on screen (or just was): evicting it would make it download and
/// fade in again on the next frame, over and over. The cache runs over budget instead — but only
/// up to [`HARD_BYTES`]: a grid of hundreds of distinct covers must not grow it without limit.
const ON_SCREEN: Duration = Duration::from_secs(10);
/// Second, unconditional cap (1.5x the budget): past it even what is on screen goes, oldest
/// first. Scrolling fast through hundreds of distinct covers keeps every one "seen", so the
/// budget alone would never evict anything.
const HARD_BYTES: usize = CACHE_BYTES * 3 / 2;
/// Downloads at once. A home page asks for dozens of covers in one frame and those downloads
/// share the background executor with the search, the lyrics and the album page.
const MAX_IN_FLIGHT: usize = 5;
/// Arrivals closer than this are announced together, so a page is not rebuilt once per cover.
const NOTIFY_BATCH: Duration = Duration::from_millis(90);

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) atic-play/0.1";

/// The biggest cover file read from disk: a cover is a few hundred KB, so anything past this is
/// not one (or would only waste memory).
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// Where a cover comes from.
#[derive(Debug, PartialEq, Eq)]
enum CoverSource {
    /// A file on this computer (`file:///…` as the local library writes it, or a plain path).
    File(PathBuf),
    /// Anything else is downloaded.
    Remote,
}

impl CoverSource {
    /// `http(s)://` is always remote, even where it would also read as a path; a `file://` URI
    /// or an absolute path is a file.
    fn of(url: &str) -> Self {
        let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Self::Remote;
        }
        play_local::path_from_file_uri(url).map_or(Self::Remote, Self::File)
    }
}

/// Which of the three decoded sizes to ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtSize {
    /// 96 px: list rows, the queue, the mini player.
    Thumb,
    /// 256 px: cards in the carousels and grids.
    Medium,
    /// 440 px: headers and the playing sheet.
    Large,
}

impl ArtSize {
    fn px(self) -> u32 {
        match self {
            ArtSize::Thumb => THUMB_PX,
            ArtSize::Medium => MEDIUM_PX,
            ArtSize::Large => COVER_PX,
        }
    }

    fn bytes(self) -> usize {
        let side = self.px() as usize;
        side * side * 4
    }
}

/// Where a cover is drawn, which decides how many pixels are worth keeping. Pure so the
/// choice can be tested; call sites ask for the size through this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverUse {
    /// Song rows, the queue, the mini player: small.
    Row,
    /// Carousel and grid cards: middle.
    Card,
    /// Album, artist and playlist headers, the playing sheet: big.
    Header,
}

impl CoverUse {
    pub fn art_size(self) -> ArtSize {
        match self {
            CoverUse::Row => ArtSize::Thumb,
            CoverUse::Card => ArtSize::Medium,
            CoverUse::Header => ArtSize::Large,
        }
    }
}

#[derive(Debug)]
struct Entry {
    image: Option<Arc<RenderImage>>,
    /// What this entry costs against [`CACHE_BYTES`]: CPU pixels plus the GPU copy.
    bytes: usize,
    /// When it was last drawn; the smallest one goes first when the cache is full.
    used: Cell<u64>,
    /// The same, as a time, to keep what is on screen.
    seen: Cell<Instant>,
}

/// What an entry of `size` costs against [`CACHE_BYTES`]: the CPU pixels plus the copy GPUI
/// uploads to the GPU atlas, so each image counts double. Pure so it can be tested.
fn charged_bytes(size: ArtSize) -> usize {
    size.bytes() * 2
}

/// A cover that could not be downloaded, and when it is worth trying again.
struct Failure {
    attempts: u8,
    retry_at: Instant,
}

pub struct CoverCache {
    agent: ureq::Agent,
    large: HashMap<String, Entry>,
    medium: HashMap<String, Entry>,
    thumbs: HashMap<String, Entry>,
    seeds: HashMap<String, Hsla>,
    pending_large: HashSet<String>,
    pending_medium: HashSet<String>,
    pending_thumbs: HashSet<String>,
    /// Covers that are waiting for a free download slot, oldest first.
    waiting: VecDeque<(String, ArtSize)>,
    /// Covers that failed (keyed by size and URL): a transient network error is retried with a
    /// short backoff instead of leaving the placeholder forever.
    failed: HashMap<(u8, String), Failure>,
    /// Evicted images whose GPU texture is still alive: dropping the texture needs a `Window`,
    /// which eviction (on a background callback) does not have, so views release them on the
    /// next `render` through [`CoverCache::take_dropped`].
    dropped: Vec<Arc<RenderImage>>,
    in_flight: usize,
    bytes: usize,
    use_tick: Cell<u64>,
    notified: bool,
}

impl CoverCache {
    pub fn new() -> Self {
        Self {
            agent: ureq::Agent::new_with_defaults(),
            large: HashMap::new(),
            medium: HashMap::new(),
            thumbs: HashMap::new(),
            seeds: HashMap::new(),
            pending_large: HashSet::new(),
            pending_medium: HashSet::new(),
            pending_thumbs: HashSet::new(),
            waiting: VecDeque::new(),
            failed: HashMap::new(),
            dropped: Vec::new(),
            in_flight: 0,
            bytes: 0,
            use_tick: Cell::new(0),
            notified: false,
        }
    }

    fn map(&self, size: ArtSize) -> &HashMap<String, Entry> {
        match size {
            ArtSize::Thumb => &self.thumbs,
            ArtSize::Medium => &self.medium,
            ArtSize::Large => &self.large,
        }
    }

    fn map_mut(&mut self, size: ArtSize) -> &mut HashMap<String, Entry> {
        match size {
            ArtSize::Thumb => &mut self.thumbs,
            ArtSize::Medium => &mut self.medium,
            ArtSize::Large => &mut self.large,
        }
    }

    fn pending(&self, size: ArtSize) -> &HashSet<String> {
        match size {
            ArtSize::Thumb => &self.pending_thumbs,
            ArtSize::Medium => &self.pending_medium,
            ArtSize::Large => &self.pending_large,
        }
    }

    fn pending_mut(&mut self, size: ArtSize) -> &mut HashSet<String> {
        match size {
            ArtSize::Thumb => &mut self.pending_thumbs,
            ArtSize::Medium => &mut self.pending_medium,
            ArtSize::Large => &mut self.pending_large,
        }
    }

    /// The images evicted since the last render, whose GPU texture still has to be released
    /// with [`gpui::Window::drop_image`]. Views call this on every `render` and drop what it
    /// returns; if the image is drawn again before that, GPUI simply re-uploads it from the
    /// `Arc` the view still holds.
    pub fn take_dropped(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.dropped)
    }

    /// Touches the entry so the LRU keeps it a while longer.
    fn use_entry(&self, entry: &Entry) -> Option<Arc<RenderImage>> {
        let tick = self.use_tick.get() + 1;
        self.use_tick.set(tick);
        entry.used.set(tick);
        entry.seen.set(Instant::now());
        entry.image.clone()
    }

    /// The image if it is already here; never starts a download.
    pub fn peek(&self, url: Option<&str>) -> Option<Arc<RenderImage>> {
        self.peek_size(url, ArtSize::Large)
    }

    /// The image of `size` if it is already here; never starts a download.
    pub fn peek_size(&self, url: Option<&str>, size: ArtSize) -> Option<Arc<RenderImage>> {
        let url = url?;
        self.map(size).get(url).and_then(|entry| self.use_entry(entry))
    }

    /// The colour the theme takes from this cover, once it is decoded.
    pub fn seed(&self, url: Option<&str>) -> Option<Hsla> {
        url.and_then(|url| self.seeds.get(url).copied())
    }

    /// The file of a cover kept for the system media panel (`MPMediaItemArtwork` needs an image
    /// on disk, not the decoded sprite of the app). It is written when the big cover arrives and
    /// survives restarts, so it is looked up on disk and not in memory.
    pub fn artwork(&self, url: Option<&str>) -> Option<PathBuf> {
        let url = url?;
        // A cover that already is a file needs no copy: the panel reads it where it is.
        if let CoverSource::File(path) = CoverSource::of(url) {
            return path.is_file().then_some(path);
        }
        let path = artwork_file_path(url)?;
        path.is_file().then_some(path)
    }

    /// The big cover for `url`, starting the download the first time it is asked for.
    pub fn image(&mut self, url: Option<&str>, cx: &mut Context<Self>) -> Option<Arc<RenderImage>> {
        self.image_size(url, ArtSize::Large, cx)
    }

    /// The cover of `size` for `url`, starting the download the first time it is asked for.
    pub fn image_size(
        &mut self,
        url: Option<&str>,
        size: ArtSize,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        let url = url?;
        if let Some(cached) = self.peek_size(Some(url), size) {
            return Some(cached);
        }
        self.request(url, size, cx);
        None
    }

    fn request(&mut self, url: &str, size: ArtSize, cx: &mut Context<Self>) {
        if self.pending(size).contains(url) {
            return;
        }
        if let Some(entry) = self.map(size).get(url)
            && entry.image.is_some()
        {
            return;
        }
        let key = (size as u8, url.to_string());
        if let Some(failure) = self.failed.get(&key) {
            if failure.attempts >= MAX_ATTEMPTS || Instant::now() < failure.retry_at {
                return;
            }
            self.failed.remove(&key);
        }
        self.pending_mut(size).insert(url.to_string());
        self.waiting.push_back((url.to_string(), size));
        self.pump(cx);
    }

    /// Starts downloads while there is room; the rest wait their turn.
    fn pump(&mut self, cx: &mut Context<Self>) {
        while self.in_flight < MAX_IN_FLIGHT {
            let Some((url, size)) = self.waiting.pop_front() else {
                break;
            };
            self.in_flight += 1;
            let agent = self.agent.clone();
            let fetched = url.clone();
            cx.spawn(async move |this, cx| {
                let source = CoverSource::of(&fetched);
                let is_file = matches!(source, CoverSource::File(_));
                let download = {
                    let agent = agent.clone();
                    let url = fetched.clone();
                    async move {
                        match source {
                            CoverSource::File(path) => read_file(&path),
                            CoverSource::Remote => fetch(&agent, &url),
                        }
                    }
                };
                let bytes = cx.background_spawn(download).await;
                let decoded = match bytes {
                    Ok(bytes) => {
                        // The panel of the system wants a file; the big cover is the one it
                        // shows. Writing it here means it is ready before the track is asked
                        // about, and it is not downloaded twice on the next launch.
                        if size == ArtSize::Large && !is_file {
                            let stored = bytes.clone();
                            let for_url = url.clone();
                            let written = cx
                                .background_spawn(async move {
                                    write_artwork(&for_url, &stored)
                                })
                                .await;
                            if let Err(err) = written {
                                log::warn!("cover {url}: could not keep it for the media panel: {err}");
                            }
                        }
                        let decode = async move { decode(&bytes, size) };
                        cx.background_spawn(decode).await
                    }
                    Err(err) => Err(err),
                };
                this.update(cx, |cache, cx| {
                    cache.in_flight = cache.in_flight.saturating_sub(1);
                    cache.pending_mut(size).remove(&url);
                    cache.store(&url, size, decoded);
                    // The slot that just freed may belong to a cover that is still waiting.
                    cache.pump(cx);
                    cache.notify_soon(cx);
                })
                .ok();
            })
            .detach();
        }
    }

    fn store(&mut self, url: &str, size: ArtSize, decoded: Result<(RenderImage, Hsla), String>) {
        let (image, bytes) = match decoded {
            Ok((image, seed)) => {
                self.seeds.entry(url.to_string()).or_insert(seed);
                self.failed.remove(&(size as u8, url.to_string()));
                (Some(Arc::new(image)), charged_bytes(size))
            }
            Err(err) => {
                self.schedule_retry(url, size, &err);
                return;
            }
        };
        // The cover that just arrived is the freshest thing in the cache.
        let tick = self.use_tick.get() + 1;
        self.use_tick.set(tick);
        let entry = Entry {
            image,
            bytes,
            used: Cell::new(tick),
            seen: Cell::new(Instant::now()),
        };
        if let Some(old) = self.map_mut(size).insert(url.to_string(), entry) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        self.bytes += bytes;
        self.trim();
    }

    /// How long to wait before asking for the cover again: short at first, then longer. A cover
    /// can fail because the CDN hiccuped, so the first retry is worth it; after the last one the
    /// session leaves the placeholder and the next launch tries again.
    fn schedule_retry(&mut self, url: &str, size: ArtSize, error: &str) {
        let key = (size as u8, url.to_string());
        let attempts = self
            .failed
            .get(&key)
            .map_or(1, |failure| failure.attempts.saturating_add(1));
        if attempts > MAX_ATTEMPTS {
            return;
        }
        let delay = retry_delay(attempts);
        log::warn!(
            "cover {url}: {error} (reintento {attempts}/{MAX_ATTEMPTS} en {} s)",
            delay.as_secs()
        );
        self.failed.insert(
            key,
            Failure {
                attempts,
                retry_at: Instant::now() + delay,
            },
        );
    }

    /// Drops the least recently drawn entries until the cache fits. Evicted images are not
    /// freed here: their GPU texture needs a `Window`, so they wait in `dropped` until the
    /// next `render` releases them (see [`CoverCache::take_dropped`]).
    fn trim(&mut self) {
        while self.bytes > CACHE_BYTES
            || self.large.len() + self.medium.len() + self.thumbs.len() > CACHE_ENTRIES
        {
            if !self.evict_one(true) {
                break;
            }
        }
        // Past the hard cap even what is on screen goes, oldest first: a fast scroll through
        // hundreds of distinct covers keeps everything "seen", so the budget above evicts nothing.
        while self.bytes > HARD_BYTES {
            if !self.evict_one(false) {
                break;
            }
        }
    }

    /// Evicts the least recently drawn entry. With `spare_screen` only what has not been drawn
    /// for [`ON_SCREEN`] may go; without it anything may. `false` when there is nothing to evict.
    fn evict_one(&mut self, spare_screen: bool) -> bool {
        let mut oldest: Option<(String, ArtSize, u64)> = None;
        for size in [ArtSize::Large, ArtSize::Medium, ArtSize::Thumb] {
            let candidate = self
                .map(size)
                .iter()
                .filter(|(_, entry)| {
                    entry.image.is_some() && (!spare_screen || entry.seen.get().elapsed() > ON_SCREEN)
                })
                .min_by_key(|(_, entry)| entry.used.get())
                .map(|(url, entry)| (url.clone(), size, entry.used.get()));
            if candidate.as_ref().is_some_and(|(_, _, used)| {
                oldest.as_ref().is_none_or(|(_, _, kept)| *used < *kept)
            }) {
                oldest = candidate;
            }
        }
        let Some((url, size, _)) = oldest else {
            return false;
        };
        if let Some(entry) = self.map_mut(size).remove(&url) {
            self.bytes = self.bytes.saturating_sub(entry.bytes);
            if let Some(image) = entry.image {
                self.dropped.push(image);
            }
        }
        if !self.large.contains_key(&url)
            && !self.medium.contains_key(&url)
            && !self.thumbs.contains_key(&url)
        {
            // The seed is tiny, but a page that saw these covers is gone too.
            self.seeds.remove(&url);
        }
        true
    }

    /// Notifies the observers at most once per [`NOTIFY_BATCH`], however many covers land.
    fn notify_soon(&mut self, cx: &mut Context<Self>) {
        if self.notified {
            return;
        }
        self.notified = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTIFY_BATCH).await;
            this.update(cx, |cache, cx| {
                cache.notified = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

fn fetch(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut response = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .map_err(|err| err.to_string())?;
    let bytes = response
        .body_mut()
        .read_to_vec()
        .map_err(|err| err.to_string())?;
    if bytes.is_empty() {
        return Err("la respuesta vino vacía".into());
    }
    Ok(bytes)
}

/// The bytes of a cover file. The errors read like the download's, so the retry and its log work
/// the same for both.
fn read_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let length = std::fs::metadata(path).map_err(|err| err.to_string())?.len();
    if length == 0 {
        return Err("el archivo de la portada está vacío".into());
    }
    if length > MAX_FILE_BYTES {
        return Err("el archivo de la portada es demasiado grande".into());
    }
    std::fs::read(path).map_err(|err| err.to_string())
}

/// Center-crops to a square, resizes to the size asked for and prepares it for GPUI's sprite
/// atlas.
fn decode(bytes: &[u8], size: ArtSize) -> Result<(RenderImage, Hsla), String> {
    let image = image::load_from_memory(bytes).map_err(|err| err.to_string())?;
    let seed = seed_of(&image);
    let side = size.px();
    let crop = image.width().min(image.height()).max(1);
    let x = (image.width() - crop) / 2;
    let y = (image.height() - crop) / 2;
    let square = image
        .crop_imm(x, y, crop, crop)
        .resize_exact(side, side, FilterType::Triangle)
        .to_rgba8();
    // The full-size original (often several MB) is no longer needed: free it before the
    // small cover is even packed, so a burst of downloads cannot stack originals.
    drop(image);
    // GPUI hands the bytes to the platform as BGRA, so swap red and blue here.
    let mut data = square.into_raw();
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(side, side, data)
        .ok_or("no se pudo armar la portada")?;
    Ok((RenderImage::new(vec![image::Frame::new(buffer)]), seed))
}

/// Where the covers kept for the system media panel go.
fn artwork_dir() -> Option<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("atic-play")
        })
    } else if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("atic-play"))
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".cache").join("atic-play"))
            })
    }?;
    Some(base.join("artwork"))
}

/// The file that holds `url`'s cover: its name is a hash of the URL, which is all that is kept.
fn artwork_file_path(url: &str) -> Option<PathBuf> {
    use std::hash::{Hash as _, Hasher as _};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    Some(artwork_dir()?.join(format!("{:016x}.img", hasher.finish())))
}

/// Keeps the cover bytes for the system media panel. The image format is whatever YouTube sent
/// (JPEG or WebP); `NSImage` reads it from the data, so the extension does not matter.
fn write_artwork(url: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let Some(path) = artwork_file_path(url) else {
        return Err(std::io::Error::other("no place for the cover files"));
    };
    if path.is_file() {
        return Ok(path);
    }
    let Some(dir) = path.parent() else {
        return Err(std::io::Error::other("the cover file has no directory"));
    };
    std::fs::create_dir_all(dir)?;
    let partial = path.with_extension("img.part");
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, &path)?;
    prune_artwork(dir);
    Ok(path)
}

/// Keeps the cover folder from growing forever: very old files are dropped once there are many.
/// They are only a cache for the system panel; the app can download any of them again.
fn prune_artwork(dir: &std::path::Path) {
    const MAX_FILES: usize = 300;

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if files.len() <= MAX_FILES {
        return;
    }
    files.sort_by_key(|(modified, _)| *modified);
    for (_, path) in files.iter().take(files.len() - MAX_FILES) {
        let _ = std::fs::remove_file(path);
    }
}

/// How many times a failed cover is retried in one run.
const MAX_ATTEMPTS: u8 = 3;

/// Backoff for a failed cover: 3 s, 10 s, 30 s. Pure so it can be tested.
fn retry_delay(attempts: u8) -> Duration {
    match attempts {
        0 | 1 => Duration::from_secs(3),
        2 => Duration::from_secs(10),
        _ => Duration::from_secs(30),
    }
}

/// The most common saturated colour of the cover, softened for use as a theme seed.
fn seed_of(image: &image::DynamicImage) -> Hsla {
    let small = image.thumbnail(48, 48).to_rgba8();
    let mut buckets = [[0f32; 4]; 24];
    for pixel in small.pixels() {
        let [r, g, b, a] = pixel.0;
        if a < 128 {
            continue;
        }
        let (h, s, l) = rgb_to_hsl(r, g, b);
        if s < 0.12 || !(0.06..0.96).contains(&l) {
            continue;
        }
        let weight = s * (1. - (l - 0.5).abs() * 1.2).max(0.05);
        let bucket = &mut buckets[((h * 24.) as usize).min(23)];
        bucket[0] += h * weight;
        bucket[1] += s * weight;
        bucket[2] += l * weight;
        bucket[3] += weight;
    }
    let best = buckets
        .iter()
        .max_by(|a, b| a[3].total_cmp(&b[3]))
        .copied()
        .unwrap_or([0.; 4]);
    if best[3] <= 0.001 {
        return hsla(0.6, 0.4, 0.5, 1.);
    }
    // Softened: the tint of the cover reaches the whole app, so a very saturated cover would
    // paint everything with it. Saturation and lightness stay in a calm band.
    hsla(
        best[0] / best[3],
        (best[1] / best[3]).clamp(0.22, 0.58),
        (best[2] / best[3]).clamp(0.4, 0.62),
        1.,
    )
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (r as f32 / 255., g as f32 / 255., b as f32 / 255.);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.;
    if (max - min).abs() < f32::EPSILON {
        return (0., 0., l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2. - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == r {
        ((g - b) / d + if g < b { 6. } else { 0. }) / 6.
    } else if max == g {
        ((b - r) / d + 2.) / 6.
    } else {
        ((r - g) / d + 4.) / 6.
    };
    (h, s, l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsl_of_primaries() {
        let (h, s, l) = rgb_to_hsl(255, 0, 0);
        assert!((h - 0.).abs() < 1e-4 && (s - 1.).abs() < 1e-4 && (l - 0.5).abs() < 1e-4);
        let (h, s, _) = rgb_to_hsl(128, 128, 128);
        assert_eq!((h, s), (0., 0.));
    }

    #[test]
    fn a_failed_cover_backs_off_and_gives_up() {
        assert_eq!(retry_delay(1), Duration::from_secs(3));
        assert_eq!(retry_delay(2), Duration::from_secs(10));
        assert_eq!(retry_delay(3), Duration::from_secs(30));
        assert!(retry_delay(3) > retry_delay(2));
        assert!(retry_delay(2) > retry_delay(1));
    }

    #[test]
    fn a_file_cover_is_told_from_a_download() {
        let folder = std::env::temp_dir().join("música de prueba").join("portada #1.jpg");
        let uri = play_local::file_uri(&folder);
        assert_eq!(CoverSource::of(&uri), CoverSource::File(folder.clone()));
        // A plain absolute path is a file too.
        assert_eq!(
            CoverSource::of(&folder.to_string_lossy()),
            CoverSource::File(folder)
        );
        for remote in [
            "https://lh3.googleusercontent.com/abc=w544",
            "http://musica.local:4533/rest/getCoverArt?id=1",
            "HTTPS://Example.test/a.jpg",
            "relative/cover.jpg",
            "",
        ] {
            assert_eq!(CoverSource::of(remote), CoverSource::Remote, "{remote}");
        }
    }

    #[test]
    fn a_missing_or_empty_cover_file_fails_like_a_download_so_it_backs_off() {
        let dir = std::env::temp_dir().join(format!("atic-play-cover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.jpg");
        std::fs::write(&empty, b"").unwrap();
        assert!(read_file(&empty).is_err());
        assert!(read_file(&dir.join("missing.jpg")).is_err());
        let real = dir.join("real.png");
        std::fs::write(&real, b"not really a png").unwrap();
        assert_eq!(read_file(&real).unwrap(), b"not really a png");
        // The bytes are not an image: the decode fails and the usual backoff takes over.
        assert!(decode(&read_file(&real).unwrap(), ArtSize::Thumb).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grey_covers_fall_back_to_a_seed() {
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([120, 120, 120, 255]),
        ));
        let seed = seed_of(&image);
        assert!(seed.s > 0.);
    }

    #[test]
    fn the_three_sizes_fit_their_purpose() {
        assert!(THUMB_PX <= 128);
        assert!(MEDIUM_PX <= 320);
        assert_eq!(COVER_PX, ArtSize::Large.px());
        assert_eq!(MEDIUM_PX, ArtSize::Medium.px());
        assert_eq!(ArtSize::Thumb.bytes(), 96 * 96 * 4);
        assert_eq!(ArtSize::Medium.bytes(), 256 * 256 * 4);
        // The byte budget holds dozens of big covers and hundreds of medium ones, counting
        // the GPU copy of each.
        assert!(CACHE_BYTES / charged_bytes(ArtSize::Large) >= 32);
        assert!(CACHE_BYTES / charged_bytes(ArtSize::Medium) >= 200);
    }

    #[test]
    fn each_entry_counts_its_cpu_pixels_and_its_gpu_copy() {
        for size in [ArtSize::Thumb, ArtSize::Medium, ArtSize::Large] {
            assert_eq!(charged_bytes(size), size.bytes() * 2);
        }
        assert_eq!(charged_bytes(ArtSize::Medium), 256 * 256 * 4 * 2);
        // The 128 MB budget is ~64 MB of CPU pixels once the GPU copy is counted.
        assert_eq!(CACHE_BYTES / 2, 64 * 1024 * 1024);
    }

    #[test]
    fn each_view_gets_the_smallest_cover_that_stays_sharp() {
        assert_eq!(CoverUse::Row.art_size(), ArtSize::Thumb);
        assert_eq!(CoverUse::Card.art_size(), ArtSize::Medium);
        assert_eq!(CoverUse::Header.art_size(), ArtSize::Large);
    }

    /// A one-pixel image with a hand-set cost, so eviction can be tested without decoding
    /// hundreds of covers.
    fn insert(cache: &mut CoverCache, url: &str, size: ArtSize, used: u64, seen: Instant) {
        let frame = image::Frame::new(image::RgbaImage::new(1, 1));
        let entry = Entry {
            image: Some(Arc::new(RenderImage::new(vec![frame]))),
            bytes: charged_bytes(size),
            used: Cell::new(used),
            seen: Cell::new(seen),
        };
        cache.bytes += entry.bytes;
        cache.map_mut(size).insert(url.to_string(), entry);
    }

    #[test]
    fn the_cache_evicts_the_least_recently_drawn_first() {
        let mut cache = CoverCache::new();
        let old = Instant::now() - Duration::from_secs(60);
        insert(&mut cache, "big", ArtSize::Large, 0, old);
        for i in 0..300u64 {
            insert(&mut cache, &format!("m{i}"), ArtSize::Medium, i + 1, old);
        }
        cache.trim();
        // The big cover was drawn first: it goes before any medium one, ...
        assert!(!cache.large.contains_key("big"));
        // ... then the stalest medium covers until the cache fits again.
        assert!(!cache.medium.contains_key("m0"));
        assert!(cache.medium.contains_key("m299"));
        assert!(cache.bytes <= CACHE_BYTES);
        // The books balance: what is left is what the counter says.
        let kept: usize = cache
            .medium
            .values()
            .chain(cache.large.values())
            .chain(cache.thumbs.values())
            .map(|entry| entry.bytes)
            .sum();
        assert_eq!(cache.bytes, kept);
        // Every eviction queued its texture for release on the next render.
        let evicted =
            301 - cache.medium.len() - cache.large.len() - cache.thumbs.len();
        assert!(evicted > 40);
        assert_eq!(cache.dropped.len(), evicted);
        // Views pick the evicted textures up and release them.
        assert_eq!(cache.take_dropped().len(), evicted);
        assert!(cache.take_dropped().is_empty());
    }

    #[test]
    fn what_is_on_screen_is_never_evicted() {
        let mut cache = CoverCache::new();
        insert(&mut cache, "a", ArtSize::Large, 1, Instant::now());
        cache.bytes = CACHE_BYTES + 1;
        cache.trim();
        // Over budget but drawn this instant: kept, and the cache runs over budget instead.
        assert!(cache.large.contains_key("a"));
        assert!(cache.dropped.is_empty());
        assert!(cache.bytes > CACHE_BYTES);
    }

    #[test]
    fn past_the_hard_cap_even_what_is_on_screen_goes() {
        let mut cache = CoverCache::new();
        // Every cover drawn this instant (a fast scroll through a grid of distinct covers), and
        // past 1.5x the budget: the soft cap alone would evict nothing.
        for i in 0..150u64 {
            insert(&mut cache, &format!("big{i:03}"), ArtSize::Large, i, Instant::now());
        }
        assert!(cache.bytes > HARD_BYTES);
        cache.trim();
        assert!(cache.bytes <= HARD_BYTES, "the cache fits again: {}", cache.bytes);
        // Oldest drawn first: the first covers went, the latest stayed.
        assert!(!cache.large.contains_key("big000"));
        assert!(cache.large.contains_key("big149"));
        assert!(!cache.dropped.is_empty());
    }

    #[test]
    fn a_medium_cover_decodes_at_its_own_size() {
        let rgba = image::RgbaImage::from_pixel(16, 16, image::Rgba([200, 30, 30, 255]));
        let dynamic = image::DynamicImage::ImageRgba8(rgba);
        let mut png = Vec::new();
        dynamic
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert!(decode(&png, ArtSize::Medium).is_ok());
        assert!(decode(&png, ArtSize::Large).is_ok());
    }
}
