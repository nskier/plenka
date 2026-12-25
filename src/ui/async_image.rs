use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use adw::glib;
use adw::gtk;
use adw::gtk::gdk::prelude::TextureExt;
use adw::gtk::prelude::{Cast, ObjectExt, WidgetExt};
use async_channel::bounded;
use bytes::Bytes;
use tokio::sync::{watch, Semaphore};
use tokio::task::AbortHandle;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::api::{Api, Session};
use crate::ui::cache::{self, CacheScope};
use crate::ui::palette::CanvasPalette;
use crate::ui::runtime;

const MAX_CONCURRENT_IMAGE_FETCHES: usize = 10;
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;
const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_DECODED_IMAGE_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_TEXTURE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_NEGATIVE_CACHE_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ImageTarget {
    Item(String, String, String, u32), // (item_id, kind, tag, max_width)
    Chapter(String, usize, String, u32), // (item_id, chapter_index, tag, max_width)
    Path(String),
}

type CacheKey = (CacheScope, ImageTarget);
type FlightKey = (CacheKey, u64);
/// `None` = pending, `Some(Some(val))` = ready, `Some(None)` = failed.
type FlightValue = (gtk::gdk::Texture, Option<CanvasPalette>);
type FlightState = Option<Option<FlightValue>>;

impl ImageTarget {
    async fn read_disk(&self, scope: &CacheScope) -> Option<Bytes> {
        match self {
            Self::Item(id, kind, tag, w) => {
                cache::read_bytes(scope, "images", &[id, kind, tag, &w.to_string()], "img").await
            }
            Self::Chapter(id, idx, tag, w) => {
                cache::read_bytes(
                    scope,
                    "images",
                    &[id, "Chapter", &idx.to_string(), tag, &w.to_string()],
                    "img",
                )
                .await
            }
            Self::Path(path) => cache::read_bytes(scope, "path_images", &[path], "img").await,
        }
    }

    async fn write_disk(&self, scope: &CacheScope, bytes: Bytes) {
        match self {
            Self::Item(id, kind, tag, w) => {
                cache::write_bytes(
                    scope,
                    "images",
                    &[id, kind, tag, &w.to_string()],
                    "img",
                    bytes,
                )
                .await
            }
            Self::Chapter(id, idx, tag, w) => {
                cache::write_bytes(
                    scope,
                    "images",
                    &[id, "Chapter", &idx.to_string(), tag, &w.to_string()],
                    "img",
                    bytes,
                )
                .await
            }
            Self::Path(path) => {
                cache::write_bytes(scope, "path_images", &[path], "img", bytes).await
            }
        }
    }

    async fn fetch(&self, api: &Api, session: &Session, gen: u64) -> anyhow::Result<Bytes> {
        match self {
            Self::Item(id, kind, tag, w) => {
                let tag = (!tag.is_empty()).then_some(tag.as_str());
                api.image_bytes_with(session, gen, id, kind, tag, *w).await
            }
            Self::Chapter(id, idx, tag, w) => {
                let tag = (!tag.is_empty()).then_some(tag.as_str());
                api.chapter_image_bytes_with(session, gen, id, *idx, tag, *w)
                    .await
                    .map(Bytes::from)
            }
            Self::Path(path) => api.get_bytes_with(session, gen, path).await,
        }
    }
}

struct ByteLru<K, V> {
    max_bytes: usize,
    total_bytes: usize,
    tick: u64,
    entries: HashMap<K, (V, usize, u64)>,
    order: BTreeMap<u64, K>,
}

impl<K: Eq + Hash + Clone, V: Clone> ByteLru<K, V> {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            total_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let (val, _, ts) = self.entries.get_mut(key)?;
        self.order.remove(ts);
        self.tick = self.tick.wrapping_add(1);
        *ts = self.tick;
        self.order.insert(self.tick, key.clone());
        Some(val.clone())
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some((_, old_bytes, ts)) = self.entries.remove(&key) {
            self.order.remove(&ts);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
        if bytes > self.max_bytes {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        self.order.insert(self.tick, key.clone());
        self.entries.insert(key, (value, bytes, self.tick));
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        while self.total_bytes > self.max_bytes {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, b, _)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(b);
            }
        }
    }
}

struct FlightSlot {
    rx: watch::Receiver<FlightState>,
    waiters: usize,
    abort_handle: AbortHandle,
    cancelled: Arc<AtomicBool>,
    flight_id: u64,
}

struct FlightTicket {
    loader: Arc<ImageLoader>,
    flight_key: FlightKey,
    flight_id: u64,
    rx: watch::Receiver<FlightState>,
}

impl FlightTicket {
    async fn wait(&mut self) -> Option<FlightValue> {
        loop {
            if let Some(outcome) = self.rx.borrow().clone() {
                return outcome;
            }
            if self.rx.changed().await.is_err() {
                return None;
            }
        }
    }
}

impl Drop for FlightTicket {
    fn drop(&mut self) {
        let mut map = self.loader.in_flight.lock().unwrap();
        let abort = map.get_mut(&self.flight_key).is_some_and(|slot| {
            if slot.flight_id == self.flight_id {
                slot.waiters = slot.waiters.saturating_sub(1);
                slot.waiters == 0
            } else {
                false
            }
        });
        if abort {
            if let Some(slot) = map.remove(&self.flight_key) {
                slot.cancelled.store(true, Ordering::Release);
                slot.abort_handle.abort();
            }
        }
    }
}

struct WorkerGuard {
    loader: Arc<ImageLoader>,
    flight_key: FlightKey,
    flight_id: u64,
    cancelled: Arc<AtomicBool>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        let mut map = self.loader.in_flight.lock().unwrap();
        if map
            .get(&self.flight_key)
            .is_some_and(|s| s.flight_id == self.flight_id)
        {
            map.remove(&self.flight_key);
        }
    }
}

enum Acquire {
    Cached(FlightValue),
    NegativeHit,
    InFlight(FlightTicket),
}

struct ImageLoader {
    textures: Mutex<ByteLru<CacheKey, FlightValue>>,
    negative: Mutex<HashMap<u64, HashSet<CacheKey>>>,
    in_flight: Mutex<HashMap<FlightKey, FlightSlot>>,
    next_flight_id: AtomicU64,
    fetch_sem: Arc<Semaphore>,
    decode_sem: Arc<Semaphore>,
}

impl ImageLoader {
    fn new(max_texture_bytes: usize, max_fetches: usize, max_decodes: usize) -> Self {
        Self {
            textures: Mutex::new(ByteLru::new(max_texture_bytes)),
            negative: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
            next_flight_id: AtomicU64::new(1),
            fetch_sem: Arc::new(Semaphore::new(max_fetches)),
            decode_sem: Arc::new(Semaphore::new(max_decodes)),
        }
    }

    fn global() -> &'static Arc<Self> {
        static LOADER: OnceLock<Arc<ImageLoader>> = OnceLock::new();
        LOADER.get_or_init(|| {
            Arc::new(Self::new(
                DEFAULT_TEXTURE_CACHE_MAX_BYTES,
                MAX_CONCURRENT_IMAGE_FETCHES,
                MAX_CONCURRENT_IMAGE_DECODES,
            ))
        })
    }

    fn is_not_found(&self, key: &CacheKey, gen: u64) -> bool {
        self.negative
            .lock()
            .unwrap()
            .get(&gen)
            .is_some_and(|s| s.contains(key))
    }

    fn record_not_found(&self, key: CacheKey, gen: u64) {
        let mut neg = self.negative.lock().unwrap();
        if neg.values().map(HashSet::len).sum::<usize>() >= MAX_NEGATIVE_CACHE_ENTRIES {
            neg.retain(|&g, _| g == gen);
            if neg.values().map(HashSet::len).sum::<usize>() >= MAX_NEGATIVE_CACHE_ENTRIES {
                neg.clear();
            }
        }
        neg.entry(gen).or_default().insert(key);
    }

    #[cfg(test)]
    fn acquire_or_start(
        self: &Arc<Self>,
        api: &Api,
        session: Session,
        gen: u64,
        key: CacheKey,
    ) -> Acquire {
        self.acquire_or_start_with_palette(api, session, gen, key, false)
    }

    fn acquire_or_start_with_palette(
        self: &Arc<Self>,
        api: &Api,
        session: Session,
        gen: u64,
        key: CacheKey,
        extract_palette: bool,
    ) -> Acquire {
        if let Some(val) = self.textures.lock().unwrap().get(&key) {
            return Acquire::Cached(val);
        }
        // Lock order: `in_flight` -> `textures` -> `negative`.
        let flight_key = (key.clone(), gen);
        let mut map = self.in_flight.lock().unwrap();
        if let Some(slot) = map.get_mut(&flight_key) {
            slot.waiters += 1;
            return Acquire::InFlight(FlightTicket {
                loader: self.clone(),
                flight_key,
                flight_id: slot.flight_id,
                rx: slot.rx.clone(),
            });
        }
        if let Some(val) = self.textures.lock().unwrap().get(&key) {
            return Acquire::Cached(val);
        }
        if self.is_not_found(&key, gen) {
            return Acquire::NegativeHit;
        }

        let (tx, rx) = watch::channel(None);
        let flight_id = self.next_flight_id.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (loader, api, worker_key, worker_cancel) = (
            self.clone(),
            api.clone(),
            flight_key.clone(),
            cancelled.clone(),
        );
        let handle = runtime().spawn(async move {
            let guard = WorkerGuard {
                loader: loader.clone(),
                flight_key: worker_key,
                flight_id,
                cancelled: worker_cancel.clone(),
            };
            let val = run_worker(
                &loader,
                &api,
                &session,
                gen,
                &key,
                extract_palette,
                &worker_cancel,
            )
            .await;
            if let Some((tex, _)) = &val {
                let bytes = usize::try_from(tex.width())
                    .unwrap_or(0)
                    .saturating_mul(usize::try_from(tex.height()).unwrap_or(0))
                    .saturating_mul(4)
                    .max(4);
                loader
                    .textures
                    .lock()
                    .unwrap()
                    .insert(key, val.clone().unwrap(), bytes);
            }
            drop(guard);
            let _ = tx.send(Some(val));
        });

        map.insert(
            flight_key.clone(),
            FlightSlot {
                rx: rx.clone(),
                waiters: 1,
                abort_handle: handle.abort_handle(),
                cancelled,
                flight_id,
            },
        );
        Acquire::InFlight(FlightTicket {
            loader: self.clone(),
            flight_key,
            flight_id,
            rx,
        })
    }
}

async fn run_worker(
    loader: &Arc<ImageLoader>,
    api: &Api,
    session: &Session,
    gen: u64,
    key: &CacheKey,
    extract_palette: bool,
    cancelled: &Arc<AtomicBool>,
) -> Option<FlightValue> {
    let (scope, target) = key;
    if api.generation() != gen || cancelled.load(Ordering::Acquire) {
        return None;
    }
    let bytes: Bytes = match target.read_disk(scope).await {
        Some(b) => b,
        None => {
            let fetched = {
                let _permit = loader.fetch_sem.acquire().await.ok()?;
                if api.generation() != gen || cancelled.load(Ordering::Acquire) {
                    return None;
                }
                target.fetch(api, session, gen).await
            };
            let bytes = match fetched {
                Ok(b) => b,
                Err(err) => {
                    if err
                        .chain()
                        .filter_map(|c| c.downcast_ref::<reqwest::Error>())
                        .any(|c| c.status() == Some(reqwest::StatusCode::NOT_FOUND))
                    {
                        loader.record_not_found(key.clone(), gen);
                    }
                    return None;
                }
            };
            let (s, t, b) = (scope.clone(), target.clone(), bytes.clone());
            runtime().spawn(async move { t.write_disk(&s, b).await });
            bytes
        }
    };
    decode_bytes(loader, bytes, extract_palette, api, gen, cancelled).await
}

async fn decode_bytes(
    loader: &Arc<ImageLoader>,
    bytes: Bytes,
    extract_palette: bool,
    api: &Api,
    gen: u64,
    cancelled: &Arc<AtomicBool>,
) -> Option<FlightValue> {
    if api.generation() != gen || cancelled.load(Ordering::Acquire) {
        return None;
    }
    let permit = loader.decode_sem.clone().acquire_owned().await.ok()?;
    if api.generation() != gen || cancelled.load(Ordering::Acquire) {
        return None;
    }
    let cancelled = cancelled.clone();
    runtime()
        .spawn_blocking(move || {
            let _permit = permit;
            (!cancelled.load(Ordering::Acquire))
                .then(|| decode_texture_in_process(bytes, extract_palette))
                .flatten()
        })
        .await
        .ok()
        .flatten()
}

struct ImageState {
    generation: AtomicU64,
    active_task: Mutex<Option<AbortHandle>>,
}

impl ImageState {
    fn cancel(&self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(handle) = self.active_task.lock().unwrap().take() {
            handle.abort();
        }
        next
    }

    fn track(&self, generation: u64, handle: AbortHandle) {
        let mut slot = self.active_task.lock().unwrap();
        if self.generation.load(Ordering::SeqCst) != generation {
            handle.abort();
        } else if let Some(prev) = slot.replace(handle) {
            prev.abort();
        }
    }

    fn is_current(&self, generation: u64, api: &Api, session_gen: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == generation && api.generation() == session_gen
    }
}

/// Async image wrapper backed by an account-scoped texture LRU, singleflight
/// deduplication, disk cache, and abort-on-destroy task cancellation.
#[derive(Clone)]
pub struct AsyncImage {
    pub picture: gtk::Picture,
    state: Arc<ImageState>,
}

impl AsyncImage {
    pub fn new() -> Self {
        let picture = gtk::Picture::new();
        picture.set_can_shrink(true);
        let state = Arc::new(ImageState {
            generation: AtomicU64::new(0),
            active_task: Mutex::new(None),
        });
        let (s1, s2) = (state.clone(), state.clone());
        picture.connect_destroy(move |_| {
            s1.cancel();
        });
        picture.add_weak_ref_notify(move || {
            s2.cancel();
        });
        AsyncImage { picture, state }
    }

    pub fn clear(&self) {
        self.state.cancel();
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
    }

    pub fn load_item_image(
        &self,
        api: &Api,
        item_id: &str,
        kind: &str,
        tag: Option<String>,
        max_width: u32,
    ) {
        self.load_item_image_inner(api, item_id, kind, tag, max_width, None);
    }

    /// Load an item image and extract its `CanvasPalette` off the GLib main
    /// thread right after decoding, invoking `on_palette` on the main thread
    /// immediately before applying the texture.
    pub fn load_item_image_with_palette<F>(
        &self,
        api: &Api,
        item_id: &str,
        kind: &str,
        tag: Option<String>,
        max_width: u32,
        on_palette: F,
    ) where
        F: FnOnce(Option<CanvasPalette>) + 'static,
    {
        self.load_item_image_inner(
            api,
            item_id,
            kind,
            tag,
            max_width,
            Some(Box::new(on_palette)),
        );
    }

    fn load_item_image_inner(
        &self,
        api: &Api,
        item_id: &str,
        kind: &str,
        tag: Option<String>,
        max_width: u32,
        on_palette: Option<Box<dyn FnOnce(Option<CanvasPalette>)>>,
    ) {
        if item_id.is_empty() || kind.is_empty() {
            self.state.cancel();
            return;
        }
        let tag = tag.filter(|t| !t.is_empty()).unwrap_or_default();
        self.load_target_with_palette(
            ImageLoader::global(),
            api,
            ImageTarget::Item(item_id.to_string(), kind.to_string(), tag, max_width),
            on_palette,
        );
    }

    pub fn load_path_image(&self, api: &Api, path: &str) {
        if path.is_empty() {
            self.state.cancel();
            return;
        }
        self.load_target(
            ImageLoader::global(),
            api,
            ImageTarget::Path(path.to_string()),
        );
    }

    fn load_target(&self, loader: &Arc<ImageLoader>, api: &Api, target: ImageTarget) {
        self.load_target_with_palette(loader, api, target, None);
    }

    fn load_target_with_palette(
        &self,
        loader: &Arc<ImageLoader>,
        api: &Api,
        target: ImageTarget,
        on_palette: Option<Box<dyn FnOnce(Option<CanvasPalette>)>>,
    ) {
        let extract_palette = on_palette.is_some();
        let generation = self.state.cancel();
        let (session, session_gen) = api.snapshot_with_generation();
        let Some(scope) = CacheScope::from_session(&session) else {
            return;
        };

        let mut ticket = match loader.acquire_or_start_with_palette(
            api,
            session,
            session_gen,
            (scope, target),
            extract_palette,
        ) {
            Acquire::Cached((tex, pal)) => {
                if let Some(on_palette) = on_palette {
                    if pal.is_some() {
                        on_palette(pal);
                        self.picture.set_paintable(Some(&tex));
                        return;
                    }
                    let (tx, rx) = bounded(1);
                    let tex_clone = tex.clone();
                    let handle = runtime().spawn_blocking(move || {
                        let pal = CanvasPalette::extract_from_texture(&tex_clone);
                        let _ = tx.try_send((tex_clone, pal));
                    });
                    self.state.track(generation, handle.abort_handle());
                    let (picture, state, api) =
                        (self.picture.downgrade(), self.state.clone(), api.clone());
                    glib::spawn_future_local(async move {
                        if let Ok((tex, pal)) = rx.recv().await {
                            if state.is_current(generation, &api, session_gen) {
                                if let Some(picture) = picture.upgrade() {
                                    on_palette(pal);
                                    picture.set_paintable(Some(&tex));
                                }
                            }
                        }
                    });
                    return;
                }
                self.picture.set_paintable(Some(&tex));
                return;
            }
            Acquire::NegativeHit => return,
            Acquire::InFlight(ticket) => ticket,
        };

        let (tx, rx) = bounded(1);
        let (state, fetch_api) = (self.state.clone(), api.clone());
        let handle = runtime().spawn(async move {
            if let Some((tex, pal)) = ticket.wait().await {
                if !state.is_current(generation, &fetch_api, session_gen) {
                    return;
                }
                let pal = if extract_palette && pal.is_none() {
                    let t = tex.clone();
                    runtime()
                        .spawn_blocking(move || CanvasPalette::extract_from_texture(&t))
                        .await
                        .ok()
                        .flatten()
                } else {
                    pal
                };
                if state.is_current(generation, &fetch_api, session_gen) {
                    let _ = tx.send((tex, pal)).await;
                }
            }
        });
        self.state.track(generation, handle.abort_handle());

        let (picture, state, api) = (self.picture.downgrade(), self.state.clone(), api.clone());
        glib::spawn_future_local(async move {
            if let Ok((tex, pal)) = rx.recv().await {
                if state.is_current(generation, &api, session_gen) {
                    if let Some(picture) = picture.upgrade() {
                        if let Some(on_palette) = on_palette {
                            on_palette(pal);
                        }
                        picture.set_paintable(Some(&tex));
                    }
                }
            }
        });
    }
}

fn webp_exif_orientation(bytes: &[u8]) -> Option<u16> {
    let mut pos = 12usize;
    let raw = loop {
        let len = u32::from_le_bytes(bytes.get(pos + 4..pos + 8)?.try_into().ok()?) as usize;
        let end = pos.checked_add(8)?.checked_add(len)?;
        if end > bytes.len() {
            return None;
        }
        if &bytes[pos..pos + 4] == b"EXIF" {
            break &bytes[pos + 8..end];
        }
        pos = end.checked_add(len & 1)?;
    };
    let tiff = raw.strip_prefix(b"Exif\0\0").unwrap_or(raw);
    let le = match tiff.get(0..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b: [u8; 2] = tiff.get(o..o + 2)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b: [u8; 4] = tiff.get(o..o + 4)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    };
    if u16_at(2)? != 0x002A {
        return None;
    }
    let ifd0 = usize::try_from(u32_at(4)?).ok()?;
    for i in 0..usize::from(u16_at(ifd0)?) {
        let e = ifd0.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        if e.checked_add(12)? > tiff.len() {
            break;
        }
        if u16_at(e)? == 0x0112 {
            let v = (u16_at(e + 2)? == 3 && u32_at(e + 4)? >= 1)
                .then(|| u16_at(e + 8))
                .flatten()?;
            return (1..=8).contains(&v).then_some(v);
        }
    }
    None
}

fn apply_exif_orientation(
    pixels: Vec<u8>,
    w: usize,
    h: usize,
    bpp: usize,
    orientation: u16,
) -> (Vec<u8>, usize, usize) {
    if !(2..=8).contains(&orientation) {
        return (pixels, w, h);
    }
    let (ow, oh) = if orientation >= 5 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; ow * oh * bpp];
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                _ => (y, w - 1 - x),
            };
            let (s, d) = ((y * w + x) * bpp, (dy * ow + dx) * bpp);
            out[d..d + bpp].copy_from_slice(&pixels[s..s + bpp]);
        }
    }
    (out, ow, oh)
}

/// Decode encoded image bytes in-process on Tokio's blocking thread pool,
/// optionally extracting `CanvasPalette` directly from decoded pixels before
/// returning the finished `gdk::Texture`.
#[cfg(test)]
pub(crate) async fn decode_texture_with_palette_off_main_thread(
    bytes: Bytes,
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    runtime()
        .spawn_blocking(move || decode_texture_in_process(bytes, extract_palette))
        .await
        .ok()
        .flatten()
}

fn decode_texture_in_process(
    bytes: Bytes,
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return decode_webp_in_process(&bytes, extract_palette);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return decode_jpeg_in_process(&bytes, extract_palette);
    }
    // Restrict GDK decoding to its native in-process loaders (PNG / TIFF) so
    // malformed or unsupported formats never fall back to gdk-pixbuf/bwrap.
    if !(bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"II*\0")
        || bytes.starts_with(b"MM\0*"))
    {
        return None;
    }
    let texture = gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).ok()?;
    let palette = extract_palette
        .then(|| CanvasPalette::extract_from_texture(&texture))
        .flatten();
    Some((texture, palette))
}

fn decode_webp_in_process(
    bytes: &[u8],
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    let mut features = std::mem::MaybeUninit::<libwebp_sys::WebPBitstreamFeatures>::zeroed();
    // SAFETY: `bytes` is valid read-only memory; `features` is valid writable storage.
    let status =
        unsafe { libwebp_sys::WebPGetFeatures(bytes.as_ptr(), bytes.len(), features.as_mut_ptr()) };
    if status != libwebp_sys::VP8StatusCode::VP8_STATUS_OK {
        return None;
    }
    let features = unsafe { features.assume_init() };
    let width = usize::try_from(features.width).ok()?;
    let height = usize::try_from(features.height).ok()?;
    if features.has_animation != 0
        || width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION as usize
        || height > MAX_IMAGE_DIMENSION as usize
    {
        return None;
    }
    let has_alpha = features.has_alpha != 0;
    let stride = width.checked_mul(if has_alpha { 4 } else { 3 })?;
    let buf_size = stride.checked_mul(height)?;
    if buf_size == 0 || buf_size > MAX_DECODED_IMAGE_BYTES {
        return None;
    }
    let stride_i32 = i32::try_from(stride).ok()?;
    let mut pixels = vec![0u8; buf_size];
    let decode = if has_alpha {
        libwebp_sys::WebPDecodeRGBAInto
    } else {
        libwebp_sys::WebPDecodeRGBInto
    };
    // SAFETY: `pixels` holds `buf_size` writable bytes matching `stride_i32 * height`.
    let out = unsafe {
        decode(
            bytes.as_ptr(),
            bytes.len(),
            pixels.as_mut_ptr(),
            buf_size,
            stride_i32,
        )
    };
    if out.is_null() {
        return None;
    }
    let bpp = if has_alpha { 4 } else { 3 };
    let (pixels, width, height) = apply_exif_orientation(
        pixels,
        width,
        height,
        bpp,
        webp_exif_orientation(bytes).unwrap_or(1),
    );
    build_memory_texture(pixels, width, height, has_alpha, extract_palette)
}

fn decode_jpeg_in_process(
    bytes: &[u8],
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_IMAGE_DIMENSION as usize)
        .set_max_height(MAX_IMAGE_DIMENSION as usize)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let width = usize::from(info.width);
    let height = usize::from(info.height);
    let out_bytes = width.checked_mul(height)?.checked_mul(3)?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION as usize
        || height > MAX_IMAGE_DIMENSION as usize
        || out_bytes > MAX_DECODED_IMAGE_BYTES
    {
        return None;
    }
    let pixels = decoder.decode().ok()?;
    if pixels.len() != out_bytes {
        return None;
    }
    build_memory_texture(pixels, width, height, false, extract_palette)
}

fn build_memory_texture(
    pixels: Vec<u8>,
    width: usize,
    height: usize,
    has_alpha: bool,
    extract_palette: bool,
) -> Option<(gtk::gdk::Texture, Option<CanvasPalette>)> {
    let palette = extract_palette
        .then(|| {
            if has_alpha {
                CanvasPalette::extract_from_rgba(&pixels, width, height)
            } else {
                CanvasPalette::extract_from_rgb(&pixels, width, height)
            }
        })
        .flatten();
    let (channels, format) = if has_alpha {
        (4usize, gtk::gdk::MemoryFormat::R8g8b8a8)
    } else {
        (3usize, gtk::gdk::MemoryFormat::R8g8b8)
    };
    let stride = width.checked_mul(channels)?;
    let texture = gtk::gdk::MemoryTexture::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        format,
        &glib::Bytes::from_owned(pixels),
        stride,
    )
    .upcast::<gtk::gdk::Texture>();
    Some((texture, palette))
}

impl AsyncImage {
    /// Load a chapter still (`/Items/{id}/Images/Chapter/{chapter_index}`)
    /// through the shared texture LRU, singleflight, and in-process decoder.
    pub fn load_chapter_image(
        &self,
        api: &Api,
        item_id: &str,
        chapter_index: usize,
        tag: Option<String>,
        max_width: u32,
    ) {
        if item_id.is_empty() {
            self.state.cancel();
            return;
        }
        let tag = tag.filter(|t| !t.is_empty()).unwrap_or_default();
        self.load_target(
            ImageLoader::global(),
            api,
            ImageTarget::Chapter(item_id.to_string(), chapter_index, tag, max_width),
        );
    }
}

impl Default for AsyncImage {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adw::gtk::gdk::prelude::{TextureExt, TextureExtManual};

    // Tiny checked-in fixtures: 1x1 RGBA PNG, 2x2 lossy VP8X+ALPH RGBA (alpha 0/128/255),
    // 3x2 odd-width RGB VP8L (last pixel 160,170,180), and 3x2 RGBA VP8L with EXIF
    // orientation 6 (little-endian II; byte 90 is orientation) and 8 (Exif\0\0 + MM).
    const PNG_1X1: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\rIDATx\x9cc\xf8\xcf\xc0\xf0\x1f\x00\x05\x00\x01\xff\x89\x99=\x1d\x00\x00\x00\x00IEND\xaeB`\x82";
    const LOSSY_RGBA: &[u8] = b"RIFF\x6c\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x10\x00\x00\x00\x01\x00\x00\x01\x00\x00ALPH\x05\x00\x00\x00\x00\x00\x80\xff\xff\x00VP8 \x40\x00\x00\x00\xd0\x01\x00\x9d\x01\x2a\x02\x00\x02\x00\x01\x00\x1c\x25\x94\x02\x74\x01\x0e\xfd\xc2\xc4\x00\x00\xfe\xf4\x17\xff\x94\xc7\x4f\x47\xd5\x3f\xcd\xc7\xff\xdd\x7e\xff\x5f\xb2\xd2\xab\x4d\xf6\x7c\x41\x9d\x89\x81\x63\xaa\xa9\xeb\xe9\xae\x04\x95\xab\x30\x80\x00\x00";
    const ODD_RGB: &[u8] = b"RIFF\x30\x00\x00\x00WEBPVP8L\x23\x00\x00\x00\x2f\x02\x40\x00\x00\x2f\x20\x16\x4c\x24\x76\xe7\xef\x99\xc4\x15\x3c\xea\x31\xff\xc9\x1a\x6a\xda\x36\x60\x43\x9d\x7f\x39\x35\xa2\xff\x31\xbd\x00";
    const EXIF_6_II: &[u8] = b"RIFF\x5a\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x18\x00\x00\x00\x02\x00\x00\x01\x00\x00VP8L\x19\x00\x00\x00\x2f\x02\x40\x00\x00\x2f\x10\x55\x88\xf9\x8f\x00\x6a\xda\x36\x60\x43\x9d\x7f\x39\x35\xa2\xff\x31\xbd\x00EXIF\x1a\x00\x00\x00II*\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00";
    const EXIF_8_MM: &[u8] = b"RIFF\x60\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x18\x00\x00\x00\x02\x00\x00\x01\x00\x00VP8L\x19\x00\x00\x00\x2f\x02\x40\x00\x00\x2f\x10\x55\x88\xf9\x8f\x00\x6a\xda\x36\x60\x43\x9d\x7f\x39\x35\xa2\xff\x31\xbd\x00EXIF\x20\x00\x00\x00Exif\x00\x00MM\x00*\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x08\x00\x00\x00\x00\x00\x00";

    fn download_pixels(tex: &gtk::gdk::Texture) -> Vec<(u8, u8, u8, u8)> {
        let (w, h) = (tex.width() as usize, tex.height() as usize);
        let mut buf = vec![0u8; w * h * 4];
        tex.download(&mut buf, w * 4);
        buf.as_chunks::<4>()
            .0
            .iter()
            .map(|&c| {
                let p = u32::from_ne_bytes(c);
                (
                    ((p >> 16) & 255) as u8,
                    ((p >> 8) & 255) as u8,
                    (p & 255) as u8,
                    (p >> 24) as u8,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn decodes_png_and_webp_with_palette_off_calling_thread() {
        let caller_thread = std::thread::current().id();
        let (decode_thread, texture) = runtime()
            .spawn_blocking(move || {
                (
                    std::thread::current().id(),
                    decode_texture_in_process(Bytes::from_static(PNG_1X1), false)
                        .unwrap()
                        .0,
                )
            })
            .await
            .unwrap();
        assert_ne!(decode_thread, caller_thread);
        assert_eq!((texture.width(), texture.height()), (1, 1));
        assert!(decode_texture_with_palette_off_main_thread(
            Bytes::from_static(b"not an image"),
            false,
        )
        .await
        .is_none());
        assert!(decode_texture_with_palette_off_main_thread(
            Bytes::from_static(b"RIFF\x10\x00\x00\x00WEBPcorrupt!!"),
            false,
        )
        .await
        .is_none());

        let (logo, _) =
            decode_texture_with_palette_off_main_thread(Bytes::from_static(LOSSY_RGBA), false)
                .await
                .unwrap();
        let px = download_pixels(&logo);
        assert_eq!((px[0].3, px[1].3, px[2].3), (0, 128, 255));

        let (odd, _) =
            decode_texture_with_palette_off_main_thread(Bytes::from_static(ODD_RGB), false)
                .await
                .unwrap();
        assert_eq!((odd.width(), odd.height()), (3, 2));
        assert_eq!(download_pixels(&odd)[5], (160, 170, 180, 255));

        let [a, b, c, d, e, f] = [10, 20, 30, 40, 50, 60].map(|r| (r, 0, 0, 255));
        let mut exif_2 = EXIF_6_II.to_vec();
        exif_2[90] = 2;
        for (bytes, dims, exp) in [
            (exif_2, (3, 2), [c, b, a, f, e, d]),
            (EXIF_6_II.to_vec(), (2, 3), [d, a, e, b, f, c]),
            (EXIF_8_MM.to_vec(), (2, 3), [c, f, b, e, a, d]),
        ] {
            let (tex, _) = decode_texture_with_palette_off_main_thread(Bytes::from(bytes), false)
                .await
                .unwrap();
            assert_eq!((tex.width(), tex.height()), dims);
            assert_eq!(download_pixels(&tex), exp);
        }

        // Verify in-process WebP decode + off-thread palette extraction parity.
        let pixels = [186u8, 36, 26, 255].repeat(64 * 36);
        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let len = unsafe {
            libwebp_sys::WebPEncodeLosslessRGBA(pixels.as_ptr(), 64, 36, 64 * 4, &mut out_ptr)
        };
        assert!(len > 0 && !out_ptr.is_null());
        let encoded = unsafe { std::slice::from_raw_parts(out_ptr, len) }.to_vec();
        unsafe { libwebp_sys::WebPFree(out_ptr.cast()) };

        let (webp_tex, palette) =
            decode_texture_with_palette_off_main_thread(Bytes::from(encoded), true)
                .await
                .unwrap();
        assert_eq!((webp_tex.width(), webp_tex.height()), (64, 36));
        assert_eq!(palette, CanvasPalette::extract_from_rgba(&pixels, 64, 36));
    }

    use crate::api::Client;
    use adw::gtk::prelude::BoxExt;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TEST_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    async fn spawn_image_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let counter = hits.clone();
        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("/slow-") {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    } else if req.contains("/delay-") {
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    if req.contains("/missing-") {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    } else {
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", TEST_PNG.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(TEST_PNG).await;
                    }
                });
            }
        });
        (base, hits, handle)
    }

    fn authed_api(base: &str) -> (Api, Session, u64, CacheScope) {
        let (api, _) = Api::new(Client::new(base, "test-dev".into()));
        let mut session = api.snapshot();
        session.user_id = Some("alice".into());
        session.token = Some("tok".into());
        api.set_session(session.clone());
        let gen = api.generation();
        let scope = CacheScope::from_session(&session).unwrap();
        (api, session, gen, scope)
    }

    #[test]
    fn byte_lru_evicts_oldest_and_respects_budget() {
        let mut lru = ByteLru::new(100);
        lru.insert("a", 1u32, 40);
        lru.insert("b", 2u32, 40);
        assert_eq!(lru.get(&"a"), Some(1));
        lru.insert("c", 3u32, 40);
        assert_eq!(
            (lru.get(&"b"), lru.get(&"a"), lru.get(&"c")),
            (None, Some(1), Some(3))
        );
        lru.insert("huge", 9u32, 200);
        assert_eq!(lru.get(&"huge"), None);
    }

    #[test]
    fn singleflight_lru_disk_cache_404_negative_cache_and_waiter_cancellation() {
        let _env = cache::test_support::TestCacheEnv::new("async-image");
        runtime().block_on(async {
            let (base, hits, server) = spawn_image_server().await;
            let (api, session, gen1, scope) = authed_api(&base);
            let loader = Arc::new(ImageLoader::new(1024 * 1024, 2, 2));

            // Singleflight coalescing (10 -> 1 HTTP), sync LRU hit, and CacheScope isolation.
            let target = ImageTarget::Path("/delay-shared.png".into());
            let key = (scope.clone(), target.clone());
            let mut tickets: Vec<_> = (0..10)
                .map(
                    |_| match loader.acquire_or_start(&api, session.clone(), gen1, key.clone()) {
                        Acquire::InFlight(t) => t,
                        _ => panic!("expected singleflight"),
                    },
                )
                .collect();
            for t in &mut tickets {
                assert_eq!(t.wait().await.unwrap().0.width(), 1);
            }
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert!(matches!(
                loader.acquire_or_start(&api, session.clone(), gen1, key.clone()),
                Acquire::Cached(_)
            ));
            let bob = (CacheScope::new(&base, "bob").unwrap(), target);
            assert!(loader.textures.lock().unwrap().get(&bob).is_none());

            // Path image persists to disk for a cold loader (0 HTTP).
            let disk_file = scope.path("path_images", &["/delay-shared.png"], "img");
            let deadline = Instant::now() + Duration::from_secs(2);
            while !disk_file.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(disk_file.exists());
            let fresh = Arc::new(ImageLoader::new(1024 * 1024, 2, 2));
            let Acquire::InFlight(mut disk_t) =
                fresh.acquire_or_start(&api, session.clone(), gen1, key)
            else {
                panic!("expected disk load");
            };
            assert!(disk_t.wait().await.is_some());
            assert_eq!(hits.load(Ordering::SeqCst), 1);

            // 404 negative cache within session; new session generation resets it.
            let miss = (scope.clone(), ImageTarget::Path("/missing-art.png".into()));
            let Acquire::InFlight(mut m1) =
                loader.acquire_or_start(&api, session.clone(), gen1, miss.clone())
            else {
                panic!("expected 404 fetch");
            };
            assert!(m1.wait().await.is_none());
            assert_eq!(hits.load(Ordering::SeqCst), 2);
            assert!(matches!(
                loader.acquire_or_start(&api, session.clone(), gen1, miss.clone()),
                Acquire::NegativeHit
            ));
            api.set_session(session.clone());
            let gen2 = api.generation();
            let Acquire::InFlight(mut m2) =
                loader.acquire_or_start(&api, session.clone(), gen2, miss)
            else {
                panic!("expected fresh fetch on new session");
            };
            assert!(m2.wait().await.is_none());
            assert_eq!(hits.load(Ordering::SeqCst), 3);

            // Dropping all waiters aborts slow workers and frees fetch permits.
            let slow: Vec<_> = (0..2)
                .map(|i| {
                    let k = (scope.clone(), ImageTarget::Path(format!("/slow-{i}.png")));
                    match loader.acquire_or_start(&api, session.clone(), gen2, k) {
                        Acquire::InFlight(t) => t,
                        _ => panic!("expected slow flight"),
                    }
                })
                .collect();
            tokio::time::sleep(Duration::from_millis(40)).await;
            assert_eq!(loader.fetch_sem.available_permits(), 0);
            drop(slow);

            let fast_key = (scope, ImageTarget::Path("/fast.png".into()));
            let Acquire::InFlight(mut fast) =
                loader.acquire_or_start(&api, session, gen2, fast_key)
            else {
                panic!("expected fast flight");
            };
            assert!(
                tokio::time::timeout(Duration::from_millis(500), fast.wait())
                    .await
                    .unwrap()
                    .is_some()
            );
            server.abort();
        });
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn destroying_async_image_widget_aborts_in_flight_load() {
        gtk::init().unwrap();
        let (base, _, server) = runtime().block_on(spawn_image_server());
        let (api, _, _, _) = authed_api(&base);
        let loader = Arc::new(ImageLoader::new(1024 * 1024, 2, 2));

        let container = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        for i in 0..2 {
            let img = AsyncImage::new();
            img.load_target(&loader, &api, ImageTarget::Path(format!("/slow-{i}.png")));
            container.append(&img.picture);
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while loader.fetch_sem.available_permits() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(loader.fetch_sem.available_permits(), 0);
        for child in crate::ui::children(&container) {
            container.remove(&child);
        }

        let visible = AsyncImage::new();
        visible.load_target(&loader, &api, ImageTarget::Path("/visible.png".into()));
        let ctx = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_millis(800);
        while visible.picture.paintable().is_none() {
            assert!(
                Instant::now() < deadline,
                "visible widget starved by zombies"
            );
            while ctx.pending() {
                ctx.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        server.abort();
    }
}
