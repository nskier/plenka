use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use adw::glib;
use adw::gtk;
use adw::gtk::gdk::prelude::TextureExt;
use adw::gtk::prelude::{ObjectExt, WidgetExt};
use async_channel::bounded;
use tokio::sync::{watch, Semaphore};
use tokio::task::AbortHandle;

use crate::api::{Api, Session};
use crate::ui::cache::{self, CacheScope};
use crate::ui::runtime;

const MAX_CONCURRENT_IMAGE_FETCHES: usize = 10;
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;
const DEFAULT_TEXTURE_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_NEGATIVE_CACHE_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ImageTarget {
    Item(String, String, String, u32), // (item_id, kind, tag, max_width)
    Path(String),
}

type CacheKey = (CacheScope, ImageTarget);
type FlightKey = (CacheKey, u64);
/// `None` = pending, `Some(Some(tex))` = ready, `Some(None)` = failed.
type FlightState = Option<Option<gtk::gdk::Texture>>;

impl ImageTarget {
    async fn read_disk(&self, scope: &CacheScope) -> Option<Vec<u8>> {
        match self {
            Self::Item(id, kind, tag, w) => {
                cache::read_bytes(scope, "images", &[id, kind, tag, &w.to_string()], "img").await
            }
            Self::Path(path) => cache::read_bytes(scope, "path_images", &[path], "img").await,
        }
    }

    async fn write_disk(&self, scope: &CacheScope, bytes: Arc<[u8]>) {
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
            Self::Path(path) => {
                cache::write_bytes(scope, "path_images", &[path], "img", bytes).await
            }
        }
    }

    async fn fetch(&self, api: &Api, session: &Session, gen: u64) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Item(id, kind, tag, w) => {
                let tag = (!tag.is_empty()).then_some(tag.as_str());
                api.image_bytes_with(session, gen, id, kind, tag, *w).await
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
    async fn wait(&mut self) -> Option<gtk::gdk::Texture> {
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
    Cached(gtk::gdk::Texture),
    NegativeHit,
    InFlight(FlightTicket),
}

struct ImageLoader {
    textures: Mutex<ByteLru<CacheKey, gtk::gdk::Texture>>,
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

    fn acquire_or_start(
        self: &Arc<Self>,
        api: &Api,
        session: Session,
        gen: u64,
        key: CacheKey,
    ) -> Acquire {
        if let Some(tex) = self.textures.lock().unwrap().get(&key) {
            return Acquire::Cached(tex);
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
        if let Some(tex) = self.textures.lock().unwrap().get(&key) {
            return Acquire::Cached(tex);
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
            let tex = run_worker(&loader, &api, &session, gen, &key, &worker_cancel).await;
            if let Some(tex) = &tex {
                let bytes = usize::try_from(tex.width())
                    .unwrap_or(0)
                    .saturating_mul(usize::try_from(tex.height()).unwrap_or(0))
                    .saturating_mul(4)
                    .max(4);
                loader
                    .textures
                    .lock()
                    .unwrap()
                    .insert(key, tex.clone(), bytes);
            }
            drop(guard);
            let _ = tx.send(Some(tex));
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
    cancelled: &Arc<AtomicBool>,
) -> Option<gtk::gdk::Texture> {
    let (scope, target) = key;
    if api.generation() != gen || cancelled.load(Ordering::Acquire) {
        return None;
    }
    let bytes: Arc<[u8]> = match target.read_disk(scope).await {
        Some(b) => Arc::from(b),
        None => {
            let fetched = {
                let _permit = loader.fetch_sem.acquire().await.ok()?;
                if api.generation() != gen || cancelled.load(Ordering::Acquire) {
                    return None;
                }
                target.fetch(api, session, gen).await
            };
            let bytes = match fetched {
                Ok(b) => Arc::<[u8]>::from(b),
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
    decode_bytes(loader, bytes, api, gen, cancelled).await
}

async fn decode_bytes(
    loader: &Arc<ImageLoader>,
    bytes: Arc<[u8]>,
    api: &Api,
    gen: u64,
    cancelled: &Arc<AtomicBool>,
) -> Option<gtk::gdk::Texture> {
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
                .then(|| gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).ok())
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
        if item_id.is_empty() || kind.is_empty() {
            self.state.cancel();
            return;
        }
        let tag = tag.filter(|t| !t.is_empty()).unwrap_or_default();
        self.load_target(
            ImageLoader::global(),
            api,
            ImageTarget::Item(item_id.to_string(), kind.to_string(), tag, max_width),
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
        let generation = self.state.cancel();
        let (session, session_gen) = api.snapshot_with_generation();
        let Some(scope) = CacheScope::from_session(&session) else {
            return;
        };

        let mut ticket = match loader.acquire_or_start(api, session, session_gen, (scope, target)) {
            Acquire::Cached(tex) => {
                self.picture.set_paintable(Some(&tex));
                return;
            }
            Acquire::NegativeHit => return,
            Acquire::InFlight(ticket) => ticket,
        };

        let (tx, rx) = bounded(1);
        let (state, fetch_api) = (self.state.clone(), api.clone());
        let handle = runtime().spawn(async move {
            if let Some(tex) = ticket.wait().await {
                if state.is_current(generation, &fetch_api, session_gen) {
                    let _ = tx.send(tex).await;
                }
            }
        });
        self.state.track(generation, handle.abort_handle());

        let (picture, state, api) = (self.picture.downgrade(), self.state.clone(), api.clone());
        glib::spawn_future_local(async move {
            if let Ok(tex) = rx.recv().await {
                if state.is_current(generation, &api, session_gen) {
                    if let Some(picture) = picture.upgrade() {
                        picture.set_paintable(Some(&tex));
                    }
                }
            }
        });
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
                assert_eq!(t.wait().await.unwrap().width(), 1);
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
