use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bytes::Bytes;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use crate::api::models::{BaseItemDto, UserDataDto, LIBRARY_BROWSE_ITEM_TYPES};
use crate::api::{Api, ItemsQuery, Session, FIELD_LIBRARY_SYNC};
use crate::config::{
    cache_dir, cache_key, collect_cache_files, enforce_cache_limit, is_protected_cache_file,
    DEFAULT_CACHE_SIZE_MB,
};
use crate::ui::runtime;

pub const SCHEMA_VERSION: i64 = 1;
const DB_FILENAME: &str = "metadata.sqlite3";
pub const VIEW_FRESHNESS_MS: i64 = 60_000;
pub const FULL_RECONCILE_INTERVAL_MS: i64 = 6 * 3600 * 1000;
const BLOB_RECONCILE_INTERVAL_MS: i64 = 24 * 3600 * 1000;
const LIBRARY_SYNC_PAGE_SIZE: u32 = 500;
const LIBRARY_SYNC_MAX_PAGES: u32 = 200;
pub const BACKGROUND_SYNC_DELAY: Duration = Duration::from_secs(2);
const BACKGROUND_SYNC_MAX_PAGES: u32 = 10;

/// Account/server identity that isolates disk and in-memory cache entries
/// across logins.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CacheScope {
    pub server_url: String,
    pub user_id: String,
}

impl CacheScope {
    pub fn new(server_url: impl Into<String>, user_id: impl Into<String>) -> Option<Self> {
        let server_url = server_url.into().trim_end_matches('/').to_string();
        let user_id = user_id.into();
        if server_url.is_empty() || user_id.is_empty() {
            return None;
        }
        Some(Self {
            server_url,
            user_id,
        })
    }

    pub fn from_session(session: &Session) -> Option<Self> {
        Self::new(
            session.base_url.as_str(),
            session.user_id.as_deref().unwrap_or_default(),
        )
    }

    pub fn scope_id(&self) -> String {
        format!(
            "{}:{}:{}",
            self.server_url.len(),
            self.server_url,
            self.user_id
        )
    }

    pub fn account_dir(&self, namespace: &str) -> PathBuf {
        cache_dir()
            .join(namespace)
            .join(cache_key(&[&self.server_url, &self.user_id]))
    }

    pub fn path(&self, namespace: &str, key_parts: &[&str], ext: &str) -> PathBuf {
        let mut parts = Vec::with_capacity(key_parts.len() + 3);
        parts.push(self.server_url.as_str());
        parts.push(self.user_id.as_str());
        parts.push(namespace);
        parts.extend_from_slice(key_parts);
        let name = cache_key(&parts);
        self.account_dir(namespace).join(format!("{name}.{ext}"))
    }
}

static NEXT_CACHE_TEMP_ID: AtomicU64 = AtomicU64::new(0);
static CACHE_SIZE_MB: AtomicU32 = AtomicU32::new(DEFAULT_CACHE_SIZE_MB);

/// Store the active disk cache size budget (in MiB) in memory so cache writes
/// never need to re-read and parse `config.json`.
pub fn set_cache_size_mb(limit_mb: u32) {
    CACHE_SIZE_MB.store(limit_mb, Ordering::Release);
}

pub fn cache_size_mb() -> u32 {
    CACHE_SIZE_MB.load(Ordering::Acquire)
}

fn write_atomic_with_store(
    path: &Path,
    bytes: &[u8],
    store: Option<&CacheStore>,
) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing cache parent directory"))?;
    std::fs::create_dir_all(dir)?;
    let id = NEXT_CACHE_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp.{}.{id}", std::process::id()));
    let write_res = (|| {
        std::fs::File::create(&tmp)?.write_all(bytes)?;
        let _io = store.map(|s| s.inner.blob_io.lock().unwrap());
        std::fs::rename(&tmp, path)?;
        if let Some(s) = store {
            let _ = s.touch_blob_locked(path, Some(bytes.len() as u64), now_ms());
        }
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

/// Refresh `mtime` on cache hits so size-based eviction removes least-recently
/// used files rather than evicting hot Home/Library assets in FIFO order.
fn touch_mtime(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Read raw bytes from a scoped cache path on Tokio's blocking pool, updating
/// its `mtime` on hit for true LRU eviction.
pub async fn read_bytes(
    scope: &CacheScope,
    namespace: &str,
    key_parts: &[&str],
    ext: &str,
) -> Option<Bytes> {
    let (root, path) = (cache_dir(), scope.path(namespace, key_parts, ext));
    let touch = path.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&path).ok()?;
        touch_mtime(&path);
        Some(Bytes::from(bytes))
    })
    .await
    .ok()
    .flatten()?;
    let ts = now_ms();
    runtime().spawn_blocking(move || {
        let _ = store_for_dir(&root).and_then(|s| s.touch_blob(&touch, None, ts));
    });
    Some(bytes)
}

/// Write raw bytes atomically to a scoped cache path on Tokio's blocking pool
/// and schedule a debounced cache eviction pass using the in-memory size cap.
pub async fn write_bytes(
    scope: &CacheScope,
    namespace: &str,
    key_parts: &[&str],
    ext: &str,
    bytes: impl AsRef<[u8]> + Send + 'static,
) {
    let (root, path) = (cache_dir(), scope.path(namespace, key_parts, ext));
    let wrote = tokio::task::spawn_blocking(move || {
        let store = store_for_dir(&root).ok();
        write_atomic_with_store(&path, bytes.as_ref(), store.as_ref()).is_ok()
    })
    .await
    .unwrap_or(false);
    if wrote {
        schedule_cache_eviction(cache_size_mb());
    }
}
struct EvictionCoordinator {
    pending_limit_mb: AtomicU32,
    dirty: AtomicBool,
    running: AtomicBool,
}

fn eviction_coordinator() -> &'static EvictionCoordinator {
    static COORDINATOR: OnceLock<EvictionCoordinator> = OnceLock::new();
    COORDINATOR.get_or_init(|| EvictionCoordinator {
        pending_limit_mb: AtomicU32::new(0),
        dirty: AtomicBool::new(false),
        running: AtomicBool::new(false),
    })
}

/// Schedule a debounced, coalesced cache eviction on Tokio's blocking pool.
/// Bursts of image writes or SpinButton changes collapse into a single walk.
pub fn schedule_cache_eviction(limit_mb: u32) {
    let coord = eviction_coordinator();
    coord.pending_limit_mb.store(limit_mb, Ordering::Release);
    coord.dirty.store(true, Ordering::Release);
    if coord
        .running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        spawn_eviction_worker(coord);
    }
}

fn spawn_eviction_worker(coord: &'static EvictionCoordinator) {
    runtime().spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(400)).await;
            while coord.dirty.swap(false, Ordering::AcqRel) {
                let limit_mb = coord.pending_limit_mb.load(Ordering::Acquire);
                let _ = tokio::task::spawn_blocking(move || {
                    enforce_cache_limit(limit_mb);
                    crate::ui::trim_c_heap();
                })
                .await;
            }
            coord.running.store(false, Ordering::Release);
            if coord.dirty.load(Ordering::Acquire)
                && coord
                    .running
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                continue;
            }
            break;
        }
    });
}

#[derive(Clone, Debug)]
pub struct CachedItem {
    pub item: BaseItemDto,
    pub is_detail: bool,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct CollectionSnapshot {
    pub items: Vec<BaseItemDto>,
    pub total: usize,
    pub updated_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    Incremental,
    FullReconcile,
}

#[derive(Clone, Debug)]
pub struct LibrarySyncOutcome {
    pub items: Vec<BaseItemDto>,
    pub total: usize,
    pub used_incremental: bool,
    pub fetched_count: usize,
}

static STALE_CUTOFF_MS: AtomicI64 = AtomicI64::new(0);

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub fn invalidate_freshness() {
    let next = now_ms().max(STALE_CUTOFF_MS.load(Ordering::Acquire)) + 1;
    STALE_CUTOFF_MS.fetch_max(next, Ordering::AcqRel);
}

fn fresh_ts() -> i64 {
    now_ms().max(STALE_CUTOFF_MS.load(Ordering::Acquire) + 1)
}

pub fn is_fresh(updated_at_ms: i64) -> bool {
    updated_at_ms > STALE_CUTOFF_MS.load(Ordering::Acquire)
        && now_ms().saturating_sub(updated_at_ms) < VIEW_FRESHNESS_MS
}

pub fn build_fts5_query(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"*", t.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

fn iso_key(raw: &str) -> String {
    let Some((d, t)) = raw.trim().split_once(['T', 't']) else {
        return raw.trim().into();
    };
    let core = t.trim_end_matches(['Z', 'z']);
    let (hms, frac) = core.split_once('.').unwrap_or((core, ""));
    let f: String = frac
        .chars()
        .take_while(char::is_ascii_digit)
        .take(7)
        .collect();
    format!("{d}T{hms}.{f:0<7}Z")
}

fn max_iso_ts(a: Option<&str>, b: Option<&str>) -> Option<String> {
    match (
        a.filter(|s| !s.trim().is_empty()),
        b.filter(|s| !s.trim().is_empty()),
    ) {
        (Some(l), Some(r)) => Some(if iso_key(l) >= iso_key(r) { l } else { r }.into()),
        (Some(v), None) | (None, Some(v)) => Some(v.into()),
        _ => None,
    }
}

/// Unified SQLite WAL + FTS5 metadata and disk-cache blob index store.
#[derive(Clone)]
pub struct CacheStore {
    inner: Arc<CacheStoreInner>,
}

struct CacheStoreInner {
    cache_root: PathBuf,
    blob_io: Mutex<()>,
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
    reconciling: AtomicBool,
}

fn is_sqlite_corruption(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, _))
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
        )
    })
}

impl CacheStore {
    pub fn open_in(cache_root: &Path) -> Result<Self> {
        std::fs::create_dir_all(cache_root)?;
        let db = cache_root.join(DB_FILENAME);
        let writer = match open_writer(&db) {
            Ok(w) => w,
            Err(e) if is_sqlite_corruption(&e) => {
                for ext in ["", "-wal", "-shm", "-journal"] {
                    let _ = std::fs::remove_file(cache_root.join(format!("{DB_FILENAME}{ext}")));
                }
                open_writer(&db)
                    .with_context(|| format!("recreating {} after {e:#}", db.display()))?
            }
            Err(e) => return Err(e),
        };
        let reader = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        reader.execute_batch("PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000; PRAGMA query_only=ON;")?;
        Ok(Self {
            inner: Arc::new(CacheStoreInner {
                cache_root: cache_root.to_path_buf(),
                blob_io: Mutex::new(()),
                writer: Mutex::new(writer),
                reader: Mutex::new(reader),
                reconciling: AtomicBool::new(false),
            }),
        })
    }

    fn rel_path(&self, path: &Path) -> Option<String> {
        path.strip_prefix(&self.inner.cache_root)
            .ok()?
            .to_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn upsert_items(
        &self,
        scope: &CacheScope,
        items: &[BaseItemDto],
        is_detail: bool,
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut conn = self.inner.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let (sid, now) = (scope.scope_id(), fresh_ts());
        for item in items {
            upsert_item_tx(&tx, &sid, item, is_detail, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically upsert detail items and replace one or more named collections.
    pub fn save_bundle(
        &self,
        scope: &CacheScope,
        details: &[BaseItemDto],
        collections: &[(&str, &[BaseItemDto])],
    ) -> Result<()> {
        let mut conn = self.inner.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let (sid, now) = (scope.scope_id(), fresh_ts());
        for item in details {
            upsert_item_tx(&tx, &sid, item, true, now)?;
        }
        for (key, items) in collections {
            replace_collection_tx(&tx, &sid, key, items, items.len(), now)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_item(&self, scope: &CacheScope, item_id: &str) -> Result<Option<CachedItem>> {
        if item_id.is_empty() {
            return Ok(None);
        }
        get_item_conn(
            &self.inner.reader.lock().unwrap(),
            &scope.scope_id(),
            item_id,
        )
    }

    pub fn update_item_watched(
        &self,
        scope: &CacheScope,
        item_id: &str,
        watched: bool,
    ) -> Result<bool> {
        let Some(mut cur) = self.get_item(scope, item_id)? else {
            return Ok(false);
        };
        let ud = cur.item.user_data.get_or_insert_default();
        ud.played = Some(watched);
        if watched {
            ud.playback_position_ticks = Some(0);
            ud.played_percentage = Some(100.0);
        }
        self.apply_user_data_updates(scope, &[(item_id.to_string(), ud.clone())])?;
        Ok(true)
    }

    pub fn apply_user_data_updates(
        &self,
        scope: &CacheScope,
        updates: &[(String, UserDataDto)],
    ) -> Result<Vec<String>> {
        if updates.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.inner.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let (sid, now) = (scope.scope_id(), fresh_ts());
        let seen: HashSet<&str> = updates.iter().map(|(id, _)| id.as_str()).collect();
        let mut parents = Vec::new();
        for (item_id, incoming_ud) in updates {
            let Some(mut cur) = get_item_conn(&tx, &sid, item_id)? else {
                continue;
            };
            let mut ud = incoming_ud.clone();
            if ud.played_percentage.is_none() {
                ud.played_percentage = if ud.played == Some(true) {
                    Some(100.0)
                } else {
                    match (ud.playback_position_ticks, cur.item.run_time_ticks) {
                        (Some(t), Some(r)) if r > 0 => {
                            Some((t as f64 / r as f64 * 100.0).clamp(0.0, 100.0))
                        }
                        _ => None,
                    }
                };
            }
            cur.item.user_data = Some(ud);
            tx.prepare_cached(
                "UPDATE items SET payload_json=?3, updated_at_ms=?4 WHERE scope=?1 AND item_id=?2",
            )?
            .execute(params![
                sid,
                item_id,
                serde_json::to_string(&cur.item)?,
                now
            ])?;
            for p in [cur.item.series_id.as_deref(), cur.item.season_id.as_deref()]
                .into_iter()
                .flatten()
            {
                if !p.is_empty() && !seen.contains(p) && !parents.iter().any(|x| x == p) {
                    parents.push(p.to_string());
                }
            }
        }
        tx.commit()?;
        Ok(parents)
    }

    pub fn parent_ids_for_items(
        &self,
        scope: &CacheScope,
        item_ids: &[String],
    ) -> Result<Vec<String>> {
        let conn = self.inner.reader.lock().unwrap();
        let sid = scope.scope_id();
        let mut stmt = conn.prepare_cached(
            "SELECT series_id, season_id FROM items WHERE scope=?1 AND item_id=?2",
        )?;
        let mut out = Vec::new();
        for id in item_ids {
            if let Some((s, sn)) = stmt
                .query_row(params![sid, id], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                })
                .optional()?
            {
                for p in [s, sn].into_iter().flatten().filter(|p| !p.is_empty()) {
                    if !out.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn remove_items(&self, scope: &CacheScope, item_ids: &[String]) -> Result<usize> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.inner.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let count = remove_items_tx(&tx, &scope.scope_id(), item_ids, fresh_ts())?;
        tx.commit()?;
        Ok(count)
    }

    pub fn mark_libraries_need_reconcile(&self, scope: &CacheScope) -> Result<()> {
        self.inner
            .writer
            .lock()
            .unwrap()
            .prepare_cached(
                "UPDATE collections SET last_full_ms=0 WHERE scope=?1 AND key LIKE 'library:%'",
            )?
            .execute(params![scope.scope_id()])?;
        Ok(())
    }

    pub fn get_collection(
        &self,
        scope: &CacheScope,
        key: &str,
    ) -> Result<Option<CollectionSnapshot>> {
        get_collection_conn(&self.inner.reader.lock().unwrap(), &scope.scope_id(), key)
    }

    pub fn checkpoint_wal(&self) {
        let _ = self
            .inner
            .writer
            .lock()
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    pub fn has_fresh_library_high_water(
        &self,
        scope: &CacheScope,
        parent_id: &str,
    ) -> Result<bool> {
        let key = format!("library:{parent_id}");
        let row: Option<(Option<String>, i64, i64)> = self
            .inner
            .reader
            .lock()
            .unwrap()
            .prepare_cached(
                "SELECT high_water, last_full_ms, schema_version FROM collections WHERE scope=?1 AND key=?2",
            )?
            .query_row(params![scope.scope_id(), key], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        Ok(matches!(
            row,
            Some((Some(_), last_full, ver))
                if ver == SCHEMA_VERSION
                    && last_full > 0
                    && now_ms().saturating_sub(last_full) < FULL_RECONCILE_INTERVAL_MS
        ))
    }

    pub fn save_series_bundle(
        &self,
        scope: &CacheScope,
        series_id: &str,
        series: &BaseItemDto,
        seasons: &[BaseItemDto],
        episodes: &[BaseItemDto],
        next_up: Option<&[BaseItemDto]>,
    ) -> Result<()> {
        let mut by_season: HashMap<String, Vec<BaseItemDto>> = seasons
            .iter()
            .filter_map(|s| {
                s.id.as_deref()
                    .filter(|id| !id.is_empty())
                    .map(|id| (format!("episodes:{id}"), Vec::new()))
            })
            .collect();
        for ep in episodes {
            if let Some(id) = ep
                .season_id
                .as_deref()
                .or(ep.parent_id.as_deref())
                .filter(|id| !id.is_empty())
            {
                by_season
                    .entry(format!("episodes:{id}"))
                    .or_default()
                    .push(ep.clone());
            }
        }
        for eps in by_season.values_mut() {
            eps.sort_by_key(|ep| ep.index_number.unwrap_or(0));
        }
        let (sk, ek) = (
            format!("seasons:{series_id}"),
            format!("series_episodes:{series_id}"),
        );
        let mut cols: Vec<(&str, &[BaseItemDto])> = vec![(&sk, seasons), (&ek, episodes)];
        cols.extend(by_season.iter().map(|(k, v)| (k.as_str(), v.as_slice())));
        if let Some(nu) = next_up {
            cols.push(("home:next_up", nu));
        }
        self.save_bundle(scope, std::slice::from_ref(series), &cols)
    }

    pub fn apply_library_full_sync(
        &self,
        scope: &CacheScope,
        parent_id: &str,
        items: &[BaseItemDto],
        total: usize,
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        let mut conn = self.inner.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let (sid, now, key) = (scope.scope_id(), fresh_ts(), format!("library:{parent_id}"));
        let prev_ids: Option<String> = tx
            .query_row(
                "SELECT item_ids_json FROM collections WHERE scope=?1 AND key=?2",
                params![sid, key],
                |r| r.get(0),
            )
            .optional()?;
        let hw = items.iter().fold(None, |a, i| {
            max_iso_ts(a.as_deref(), i.date_last_saved.as_deref())
        });
        let total = total.max(items.len());
        replace_collection_tx(&tx, &sid, &key, items, total, now)?;
        tx.execute("UPDATE collections SET high_water=?3, last_full_ms=?4, schema_version=?5 WHERE scope=?1 AND key=?2", params![sid, key, hw, now, SCHEMA_VERSION])?;
        let new_ids: HashSet<&str> = items
            .iter()
            .filter_map(|i| i.id.as_deref().filter(|id| !id.is_empty()))
            .collect();
        let is_boxset = tx
            .query_row(
                "SELECT item_type FROM items WHERE scope=?1 AND item_id=?2",
                params![sid, parent_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .as_deref()
            == Some("BoxSet");
        if is_boxset {
            tx.execute(
                "DELETE FROM items WHERE scope=?1 AND (parent_id=?2 OR item_id IN (SELECT value FROM json_each(?3)))
                 AND NOT EXISTS (SELECT 1 FROM collections c, json_each(c.item_ids_json) j WHERE c.scope=items.scope AND j.value=items.item_id)",
                params![sid, parent_id, prev_ids.as_deref().unwrap_or("[]")],
            )?;
        } else {
            let mut removed: Vec<String> = prev_ids
                .as_deref()
                .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|id| !new_ids.contains(id.as_str()))
                .collect();
            let direct: Vec<String> = tx
                .prepare_cached("SELECT item_id FROM items WHERE scope=?1 AND parent_id=?2")?
                .query_map(params![sid, parent_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in direct {
                if !new_ids.contains(id.as_str()) && !removed.contains(&id) {
                    removed.push(id);
                }
            }
            if !removed.is_empty() {
                remove_items_tx(&tx, &sid, &removed, now)?;
            }
        }
        let out = get_collection_conn(&tx, &sid, &key)?
            .map(|s| (s.items, s.total))
            .unwrap_or_else(|| (items.to_vec(), total));
        tx.commit()?;
        Ok(out)
    }

    pub fn apply_library_delta_sync(
        &self,
        scope: &CacheScope,
        parent_id: &str,
        deltas: &[BaseItemDto],
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        let mut conn = self.inner.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let (sid, now, key) = (scope.scope_id(), fresh_ts(), format!("library:{parent_id}"));
        let mut hw: Option<String> = tx
            .query_row(
                "SELECT high_water FROM collections WHERE scope=?1 AND key=?2",
                params![sid, key],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let mut ids = Vec::with_capacity(deltas.len());
        for item in deltas {
            hw = max_iso_ts(hw.as_deref(), item.date_last_saved.as_deref());
            if let Some(id) = item.id.as_deref().filter(|id| !id.is_empty()) {
                upsert_item_tx(&tx, &sid, item, false, now)?;
                ids.push(id);
            }
        }
        let mut by_id: HashMap<String, BaseItemDto> = get_collection_conn(&tx, &sid, &key)?
            .into_iter()
            .flat_map(|s| s.items)
            .filter_map(|i| Some((i.id.clone().filter(|id| !id.is_empty())?, i)))
            .collect();
        for id in &ids {
            if let Some(fresh) = get_item_conn(&tx, &sid, id)? {
                by_id.insert((*id).to_string(), fresh.item);
            }
        }
        let mut merged: Vec<BaseItemDto> = by_id.into_values().collect();
        merged.sort_by_cached_key(|i| {
            (
                i.sort_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or(i.name.as_deref())
                    .unwrap_or("")
                    .to_lowercase(),
                i.id.clone().unwrap_or_default(),
            )
        });
        let id_list: Vec<&str> = merged.iter().filter_map(|i| i.id.as_deref()).collect();
        let total = merged.len();
        tx.execute("UPDATE collections SET item_ids_json=?3, total=?4, updated_at_ms=?5, high_water=?6 WHERE scope=?1 AND key=?2", params![sid, key, serde_json::to_string(&id_list)?, total as i64, now, hw])?;
        tx.commit()?;
        Ok((merged, total))
    }

    pub fn search_local_items(
        &self,
        scope: &CacheScope,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        let Some(fts) = build_fts5_query(query) else {
            return Ok((Vec::new(), 0));
        };
        let conn = self.inner.reader.lock().unwrap();
        let sid = scope.scope_id();
        let mut stmt = conn.prepare_cached(
            "SELECT i.payload_json FROM items_fts JOIN items i ON i.rowid=items_fts.rowid
             WHERE items_fts MATCH ?1 AND i.scope=?2 AND i.item_type IN ('Movie','Series','Video','MusicVideo','BoxSet')
             ORDER BY bm25(items_fts,10.0,8.0,6.0,1.0,3.0,2.0) ASC, i.sort_name ASC LIMIT ?3",
        )?;
        let items: Vec<BaseItemDto> = stmt
            .query_map(params![fts, sid, limit.max(1) as i64], |r| {
                r.get::<_, String>(0)
            })?
            .filter_map(|r| serde_json::from_str(&r.ok()?).ok())
            .collect();
        let total = if items.len() < limit {
            items.len()
        } else {
            let n: i64 = conn.prepare_cached("SELECT COUNT(*) FROM items_fts JOIN items i ON i.rowid=items_fts.rowid WHERE items_fts MATCH ?1 AND i.scope=?2 AND i.item_type IN ('Movie','Series','Video','MusicVideo','BoxSet')")?.query_row(params![fts, sid], |r| r.get(0))?;
            usize::try_from(n.max(0)).unwrap_or(items.len())
        };
        Ok((items, total))
    }

    pub fn touch_blob(&self, path: &Path, write_size: Option<u64>, accessed_ms: i64) -> Result<()> {
        let _io = self.inner.blob_io.lock().unwrap();
        self.touch_blob_locked(path, write_size, accessed_ms)
    }

    fn touch_blob_locked(
        &self,
        path: &Path,
        write_size: Option<u64>,
        accessed_ms: i64,
    ) -> Result<()> {
        let Some(rel) = self.rel_path(path) else {
            return Ok(());
        };
        let mut conn = self.inner.writer.lock().unwrap();
        let sz = match write_size {
            Some(sz) => sz,
            None => {
                if conn
                    .prepare_cached("UPDATE blob_files SET last_accessed_ms=?2 WHERE rel_path=?1")?
                    .execute(params![rel, accessed_ms])?
                    > 0
                {
                    return Ok(());
                }
                let Ok(meta) = std::fs::metadata(path) else {
                    return Ok(());
                };
                meta.len()
            }
        };
        let tx = conn.transaction()?;
        let prev: Option<i64> = tx
            .prepare_cached("SELECT size_bytes FROM blob_files WHERE rel_path=?1")?
            .query_row(params![rel], |r| r.get(0))
            .optional()?;
        let sz = i64::try_from(sz).unwrap_or(i64::MAX);
        tx.prepare_cached("INSERT INTO blob_files (rel_path,size_bytes,last_accessed_ms) VALUES (?1,?2,?3) ON CONFLICT(rel_path) DO UPDATE SET size_bytes=excluded.size_bytes, last_accessed_ms=excluded.last_accessed_ms")?
            .execute(params![rel, sz, accessed_ms])?;
        let (db, dc) = prev.map_or((sz, 1i64), |old| (sz - old, 0));
        tx.prepare_cached("UPDATE blob_stats SET total_bytes=MAX(0,total_bytes+?1), file_count=MAX(0,file_count+?2) WHERE id=1")?
            .execute(params![db, dc])?;
        tx.commit()?;
        Ok(())
    }

    pub fn enforce_blob_limit_bytes(&self, limit_bytes: u64) -> Result<(usize, u64)> {
        let cur = blob_total_bytes(&self.inner.reader.lock().unwrap())?;
        if cur <= limit_bytes {
            return Ok((0, cur));
        }
        let _io = self.inner.blob_io.lock().unwrap();
        let mut conn = self.inner.writer.lock().unwrap();
        let tx = conn.transaction()?;
        let cur = blob_total_bytes(&tx)?;
        if cur <= limit_bytes {
            return Ok((0, cur));
        }
        let candidates: Vec<String> = {
            let mut stmt = tx.prepare_cached("SELECT rel_path, size_bytes FROM blob_files ORDER BY last_accessed_ms ASC, rel_path ASC")?;
            let (mut rows, mut out, mut acc) = (stmt.query([])?, Vec::new(), 0u64);
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
                acc = acc.saturating_add(r.get::<_, i64>(1)?.max(0) as u64);
                if acc >= cur - limit_bytes {
                    break;
                }
            }
            out
        };
        let (mut evicted, mut bytes) = (0usize, 0u64);
        {
            let mut del =
                tx.prepare_cached("DELETE FROM blob_files WHERE rel_path=?1 RETURNING size_bytes")?;
            for rel in &candidates {
                let full = self.inner.cache_root.join(rel);
                let removed = is_protected_cache_file(&full)
                    || matches!(std::fs::remove_file(&full), Ok(()) | Err(_) if !full.exists());
                if removed {
                    if let Some(sz) = del
                        .query_row(params![rel], |r| r.get::<_, i64>(0))
                        .optional()?
                    {
                        evicted += 1;
                        bytes = bytes.saturating_add(sz.max(0) as u64);
                    }
                }
            }
        }
        tx.prepare_cached("UPDATE blob_stats SET total_bytes=MAX(0,total_bytes-?1), file_count=MAX(0,file_count-?2) WHERE id=1")?
            .execute(params![i64::try_from(bytes).unwrap_or(i64::MAX), evicted as i64])?;
        let rem = blob_total_bytes(&tx)?;
        tx.commit()?;
        Ok((evicted, rem))
    }

    pub fn reconcile_blobs_if_due(&self, force: bool) -> Result<bool> {
        if !force {
            let last: i64 = self
                .inner
                .reader
                .lock()
                .unwrap()
                .prepare_cached("SELECT last_reconcile_ms FROM blob_stats WHERE id=1")?
                .query_row([], |r| r.get(0))?;
            if last > 0 && now_ms().saturating_sub(last) < BLOB_RECONCILE_INTERVAL_MS {
                return Ok(false);
            }
        }
        if self.inner.reconciling.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        let res = (|| {
            let _io = self.inner.blob_io.lock().unwrap();
            for legacy in ["libraries", "series", "details"] {
                let _ = std::fs::remove_dir_all(self.inner.cache_root.join(legacy));
            }
            let mut files = Vec::new();
            collect_cache_files(&self.inner.cache_root, &mut files);
            let on_disk: HashMap<String, (u64, i64)> = files
                .into_iter()
                .filter_map(|(p, sz, mt)| {
                    let ms = mt
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        .min(i64::MAX as u128) as i64;
                    Some((self.rel_path(&p)?, (sz, ms)))
                })
                .collect();
            let mut conn = self.inner.writer.lock().unwrap();
            let tx = conn.transaction()?;
            let tracked: Vec<String> = tx
                .prepare("SELECT rel_path FROM blob_files")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            {
                let mut del = tx.prepare("DELETE FROM blob_files WHERE rel_path=?1")?;
                for rel in tracked {
                    if !on_disk.contains_key(&rel) {
                        del.execute(params![rel])?;
                    }
                }
                let mut up = tx.prepare("INSERT INTO blob_files (rel_path,size_bytes,last_accessed_ms) VALUES (?1,?2,?3) ON CONFLICT(rel_path) DO UPDATE SET size_bytes=excluded.size_bytes")?;
                for (rel, (sz, ms)) in &on_disk {
                    up.execute(params![rel, i64::try_from(*sz).unwrap_or(i64::MAX), *ms])?;
                }
            }
            let (tb, fc): (i64, i64) = tx.query_row(
                "SELECT COALESCE(SUM(size_bytes),0), COUNT(*) FROM blob_files",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            tx.execute("UPDATE blob_stats SET total_bytes=?1, file_count=?2, last_reconcile_ms=?3 WHERE id=1", params![tb, fc, now_ms()])?;
            tx.commit()?;
            Ok(true)
        })();
        self.inner.reconciling.store(false, Ordering::Release);
        res
    }
}

fn blob_total_bytes(conn: &Connection) -> Result<u64> {
    Ok(conn
        .prepare_cached("SELECT total_bytes FROM blob_stats WHERE id=1")?
        .query_row([], |r| r.get::<_, i64>(0))?
        .max(0) as u64)
}

fn open_writer(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000;")?;
    if conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? < SCHEMA_VERSION {
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS items (
                 rowid INTEGER PRIMARY KEY, scope TEXT NOT NULL, item_id TEXT NOT NULL,
                 parent_id TEXT, series_id TEXT, season_id TEXT, item_type TEXT NOT NULL,
                 name TEXT NOT NULL DEFAULT '', original_title TEXT NOT NULL DEFAULT '',
                 sort_name TEXT NOT NULL DEFAULT '', series_name TEXT NOT NULL DEFAULT '',
                 overview TEXT NOT NULL DEFAULT '', genres_text TEXT NOT NULL DEFAULT '',
                 studios_text TEXT NOT NULL DEFAULT '', etag TEXT, date_last_saved TEXT,
                 index_number INTEGER, is_detail INTEGER NOT NULL DEFAULT 0,
                 updated_at_ms INTEGER NOT NULL, payload_json TEXT NOT NULL, UNIQUE(scope, item_id)
             );
             CREATE INDEX IF NOT EXISTS idx_items_parent ON items(scope, parent_id);
             CREATE INDEX IF NOT EXISTS idx_items_series ON items(scope, series_id);
             CREATE INDEX IF NOT EXISTS idx_items_season ON items(scope, season_id);
             CREATE INDEX IF NOT EXISTS idx_items_type ON items(scope, item_type);
             CREATE INDEX IF NOT EXISTS idx_items_saved ON items(scope, date_last_saved);
             CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
                 name, original_title, series_name, overview, genres_text, studios_text,
                 content='items', content_rowid='rowid', tokenize='unicode61 remove_diacritics 2'
             );
             CREATE TRIGGER IF NOT EXISTS items_ai AFTER INSERT ON items BEGIN
                 INSERT INTO items_fts(rowid,name,original_title,series_name,overview,genres_text,studios_text)
                 VALUES (new.rowid,new.name,new.original_title,new.series_name,new.overview,new.genres_text,new.studios_text);
             END;
             CREATE TRIGGER IF NOT EXISTS items_ad AFTER DELETE ON items BEGIN
                 INSERT INTO items_fts(items_fts,rowid,name,original_title,series_name,overview,genres_text,studios_text)
                 VALUES ('delete',old.rowid,old.name,old.original_title,old.series_name,old.overview,old.genres_text,old.studios_text);
             END;
             CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE OF name,original_title,series_name,overview,genres_text,studios_text ON items BEGIN
                 INSERT INTO items_fts(items_fts,rowid,name,original_title,series_name,overview,genres_text,studios_text)
                 VALUES ('delete',old.rowid,old.name,old.original_title,old.series_name,old.overview,old.genres_text,old.studios_text);
                 INSERT INTO items_fts(rowid,name,original_title,series_name,overview,genres_text,studios_text)
                 VALUES (new.rowid,new.name,new.original_title,new.series_name,new.overview,new.genres_text,new.studios_text);
             END;
             CREATE TABLE IF NOT EXISTS collections (
                 scope TEXT NOT NULL, key TEXT NOT NULL, item_ids_json TEXT NOT NULL,
                 total INTEGER NOT NULL DEFAULT 0, high_water TEXT, last_full_ms INTEGER NOT NULL DEFAULT 0,
                 updated_at_ms INTEGER NOT NULL DEFAULT 0, schema_version INTEGER NOT NULL DEFAULT 1, PRIMARY KEY (scope, key)
             );
             CREATE TABLE IF NOT EXISTS blob_files (rel_path TEXT PRIMARY KEY, size_bytes INTEGER NOT NULL, last_accessed_ms INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_blob_lru ON blob_files(last_accessed_ms ASC, rel_path ASC);
             CREATE TABLE IF NOT EXISTS blob_stats (id INTEGER PRIMARY KEY CHECK (id=1), total_bytes INTEGER NOT NULL DEFAULT 0, file_count INTEGER NOT NULL DEFAULT 0, last_reconcile_ms INTEGER NOT NULL DEFAULT 0);
             INSERT OR IGNORE INTO blob_stats(id,total_bytes,file_count,last_reconcile_ms) VALUES (1,0,0,0);
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }
    Ok(conn)
}

fn get_item_conn(conn: &Connection, sid: &str, item_id: &str) -> Result<Option<CachedItem>> {
    let row: Option<(String, i64, i64)> = conn.prepare_cached("SELECT payload_json, is_detail, updated_at_ms FROM items WHERE scope=?1 AND item_id=?2")?.query_row(params![sid, item_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    Ok(row.and_then(|(j, d, ts)| {
        Some(CachedItem {
            item: serde_json::from_str(&j).ok()?,
            is_detail: d != 0,
            updated_at_ms: ts,
        })
    }))
}

fn upsert_item_tx(
    conn: &Connection,
    sid: &str,
    incoming: &BaseItemDto,
    incoming_detail: bool,
    now: i64,
) -> Result<()> {
    let Some(item_id) = incoming.id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(());
    };
    let (m, is_detail) = match get_item_conn(conn, sid, item_id)? {
        Some(prev) => prev
            .item
            .merge_with_incoming(incoming, incoming_detail, prev.is_detail),
        None => (incoming.clone(), incoming_detail),
    };
    let name = m.name.as_deref().unwrap_or("");
    let sort_name = m
        .sort_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
        .to_lowercase();
    let genres = m.genres.as_ref().map(|g| g.join(" ")).unwrap_or_default();
    let studios = m
        .studios
        .as_ref()
        .map(|s| {
            s.iter()
                .filter_map(|x| x.name.as_deref())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let season_id = m.season_id.as_deref().or_else(|| {
        (m.item_type() == "Episode")
            .then_some(m.parent_id.as_deref())
            .flatten()
    });
    conn.prepare_cached(
        "INSERT INTO items (scope,item_id,parent_id,series_id,season_id,item_type,name,original_title,sort_name,series_name,overview,genres_text,studios_text,etag,date_last_saved,index_number,is_detail,updated_at_ms,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
         ON CONFLICT(scope,item_id) DO UPDATE SET parent_id=excluded.parent_id,series_id=excluded.series_id,season_id=excluded.season_id,item_type=excluded.item_type,name=excluded.name,original_title=excluded.original_title,sort_name=excluded.sort_name,series_name=excluded.series_name,overview=excluded.overview,genres_text=excluded.genres_text,studios_text=excluded.studios_text,etag=excluded.etag,date_last_saved=excluded.date_last_saved,index_number=excluded.index_number,is_detail=excluded.is_detail,updated_at_ms=excluded.updated_at_ms,payload_json=excluded.payload_json",
    )?.execute(params![sid, item_id, m.parent_id.as_deref(), m.series_id.as_deref(), season_id, m.item_type(), name, m.original_title.as_deref().unwrap_or(""), sort_name, m.series_name.as_deref().unwrap_or(""), m.overview.as_deref().unwrap_or(""), genres, studios, m.etag.as_deref(), m.date_last_saved.as_deref(), m.index_number, i64::from(is_detail), now, serde_json::to_string(&m)?])?;
    Ok(())
}

fn remove_items_tx(tx: &Connection, sid: &str, item_ids: &[String], now: i64) -> Result<usize> {
    let mut removed: HashSet<String> = item_ids
        .iter()
        .filter(|id| !id.is_empty())
        .cloned()
        .collect();
    if removed.is_empty() {
        return Ok(0);
    }
    {
        let mut del = tx.prepare_cached(
            "DELETE FROM items WHERE scope=?1 AND (item_id=?2 OR series_id=?2 OR season_id=?2) RETURNING item_id",
        )?;
        for id in item_ids.iter().filter(|id| !id.is_empty()) {
            removed.extend(
                del.query_map(params![sid, id], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
    }
    let cols: Vec<(String, String)> = tx
        .prepare_cached("SELECT key, item_ids_json FROM collections WHERE scope=?1")?
        .query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut upd = tx.prepare_cached(
        "UPDATE collections SET item_ids_json=?3, total=?4, updated_at_ms=?5 WHERE scope=?1 AND key=?2",
    )?;
    for (key, ids_json) in cols {
        if let Ok(mut ids) = serde_json::from_str::<Vec<String>>(&ids_json) {
            let before = ids.len();
            ids.retain(|id| !removed.contains(id));
            if ids.len() != before {
                upd.execute(params![
                    sid,
                    key,
                    serde_json::to_string(&ids)?,
                    ids.len() as i64,
                    now
                ])?;
            }
        }
    }
    Ok(removed.len())
}

fn replace_collection_tx(
    conn: &Connection,
    sid: &str,
    key: &str,
    items: &[BaseItemDto],
    total: usize,
    now: i64,
) -> Result<()> {
    let (mut seen, mut ids) = (
        HashSet::with_capacity(items.len()),
        Vec::with_capacity(items.len()),
    );
    for item in items {
        upsert_item_tx(conn, sid, item, false, now)?;
        if let Some(id) = item.id.as_deref().filter(|id| !id.is_empty()) {
            if seen.insert(id) {
                ids.push(id);
            }
        }
    }
    conn.prepare_cached("INSERT INTO collections (scope,key,item_ids_json,total,updated_at_ms) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(scope,key) DO UPDATE SET item_ids_json=excluded.item_ids_json,total=excluded.total,updated_at_ms=excluded.updated_at_ms")?.execute(params![sid, key, serde_json::to_string(&ids)?, total.max(ids.len()) as i64, now])?;
    Ok(())
}

fn get_collection_conn(
    conn: &Connection,
    sid: &str,
    key: &str,
) -> Result<Option<CollectionSnapshot>> {
    let Some((ids_json, total, updated_at_ms)) = conn
        .prepare_cached(
            "SELECT item_ids_json, total, updated_at_ms FROM collections WHERE scope=?1 AND key=?2",
        )?
        .query_row(params![sid, key], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let mut stmt = conn.prepare_cached("SELECT i.payload_json FROM json_each(?2) j JOIN items i ON i.scope=?1 AND i.item_id=j.value ORDER BY CAST(j.key AS INTEGER) ASC")?;
    let items: Vec<BaseItemDto> = stmt
        .query_map(params![sid, ids_json], |r| r.get::<_, String>(0))?
        .filter_map(|r| serde_json::from_str(&r.ok()?).ok())
        .collect();
    Ok(Some(CollectionSnapshot {
        total: usize::try_from(total.max(0))
            .unwrap_or(items.len())
            .max(items.len()),
        items,
        updated_at_ms,
    }))
}

pub fn store_for_dir(dir: &Path) -> Result<CacheStore> {
    static REG: OnceLock<Mutex<HashMap<PathBuf, CacheStore>>> = OnceLock::new();
    let mut reg = REG
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    if let Some(existing) = reg.get(dir) {
        return Ok(existing.clone());
    }
    let opened = CacheStore::open_in(dir)?;
    reg.insert(dir.to_path_buf(), opened.clone());
    Ok(opened)
}

pub fn default_store() -> Result<CacheStore> {
    store_for_dir(&cache_dir())
}

pub async fn with_store<T: Send + 'static, F: FnOnce(&CacheStore) -> Result<T> + Send + 'static>(
    f: F,
) -> Option<T> {
    tokio::task::spawn_blocking(move || f(&default_store().ok()?).ok())
        .await
        .ok()
        .flatten()
}

pub async fn sync_library(
    api: &Api,
    session: &Session,
    generation: u64,
    scope: &CacheScope,
    parent_id: &str,
    mode: SyncMode,
) -> Result<LibrarySyncOutcome> {
    let store = tokio::task::spawn_blocking(default_store).await??;
    sync_library_with_store(&store, api, session, generation, scope, parent_id, mode).await
}

pub async fn sync_library_with_store(
    store: &CacheStore,
    api: &Api,
    session: &Session,
    generation: u64,
    scope: &CacheScope,
    parent_id: &str,
    mode: SyncMode,
) -> Result<LibrarySyncOutcome> {
    sync_library_capped(
        store,
        api,
        session,
        generation,
        scope,
        parent_id,
        mode,
        LIBRARY_SYNC_MAX_PAGES,
        &|| false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn sync_library_capped(
    store: &CacheStore,
    api: &Api,
    session: &Session,
    generation: u64,
    scope: &CacheScope,
    parent_id: &str,
    mode: SyncMode,
    max_pages: u32,
    should_pause: &(dyn Fn() -> bool + Sync),
) -> Result<LibrarySyncOutcome> {
    let (st, sid, key) = (
        store.clone(),
        scope.scope_id(),
        format!("library:{parent_id}"),
    );
    let meta: Option<(Option<String>, i64, i64)> = tokio::task::spawn_blocking(move || {
        st.inner.reader.lock().unwrap().prepare_cached("SELECT high_water, last_full_ms, schema_version FROM collections WHERE scope=?1 AND key=?2")?.query_row(params![sid, key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().map_err(anyhow::Error::from)
    }).await??;
    let hw = match (mode, meta) {
        (SyncMode::Incremental, Some((hw, last_full, ver)))
            if ver == SCHEMA_VERSION
                && last_full > 0
                && now_ms().saturating_sub(last_full) < FULL_RECONCILE_INTERVAL_MS =>
        {
            hw
        }
        _ => None,
    };
    if let Some(hw) = hw {
        match fetch_library_pages(
            api,
            session,
            generation,
            parent_id,
            Some(&hw),
            max_pages,
            should_pause,
        )
        .await
        {
            Ok((deltas, _)) => {
                anyhow::ensure!(api.generation() == generation, "session changed");
                let fetched_count = deltas.len();
                let (st, sc, pid) = (store.clone(), scope.clone(), parent_id.to_string());
                let (items, total) = tokio::task::spawn_blocking(move || {
                    st.apply_library_delta_sync(&sc, &pid, &deltas)
                })
                .await??;
                return Ok(LibrarySyncOutcome {
                    items,
                    total,
                    used_incremental: true,
                    fetched_count,
                });
            }
            Err(err) if is_delta_rejected(&err) => {}
            Err(err) => return Err(err),
        }
    }
    let (all_items, total_count) = fetch_library_pages(
        api,
        session,
        generation,
        parent_id,
        None,
        max_pages,
        should_pause,
    )
    .await?;
    anyhow::ensure!(api.generation() == generation, "session changed");
    let fetched_count = all_items.len();
    let (st, sc, pid) = (store.clone(), scope.clone(), parent_id.to_string());
    let (items, total) = tokio::task::spawn_blocking(move || {
        st.apply_library_full_sync(&sc, &pid, &all_items, total_count)
    })
    .await??;
    Ok(LibrarySyncOutcome {
        items,
        total,
        used_incremental: false,
        fetched_count,
    })
}

fn is_delta_rejected(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|c| c.downcast_ref::<reqwest::Error>())
        .any(|e| {
            matches!(
                e.status(),
                Some(reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY)
            )
        })
}

async fn fetch_library_pages(
    api: &Api,
    session: &Session,
    generation: u64,
    parent_id: &str,
    min_date_last_saved: Option<&str>,
    max_pages: u32,
    should_pause: &(dyn Fn() -> bool + Sync),
) -> Result<(Vec<BaseItemDto>, usize)> {
    let max_items = (max_pages as usize).saturating_mul(LIBRARY_SYNC_PAGE_SIZE as usize);
    let (mut collected, mut total_reported, mut complete) = (Vec::new(), 0usize, false);
    for page in 0..max_pages {
        anyhow::ensure!(
            api.generation() == generation && !should_pause(),
            "library sync cancelled"
        );
        let start = page * LIBRARY_SYNC_PAGE_SIZE;
        let (batch, total) = api
            .query_items_with_session(
                session,
                generation,
                &ItemsQuery {
                    parent_id: Some(parent_id),
                    item_types: LIBRARY_BROWSE_ITEM_TYPES,
                    recursive: true,
                    sort_by: Some("SortName"),
                    sort_order: Some("Ascending"),
                    min_date_last_saved,
                    fields: Some(FIELD_LIBRARY_SYNC),
                    start_index: (start > 0).then_some(start),
                    limit: Some(LIBRARY_SYNC_PAGE_SIZE),
                    enable_total_record_count: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        let n = batch.len();
        total_reported = total_reported.max(total);
        anyhow::ensure!(
            total_reported <= max_items,
            "library sync exceeded {max_pages}-page safety cap ({total_reported} items)"
        );
        collected.extend(batch);
        if n < LIBRARY_SYNC_PAGE_SIZE as usize || collected.len() >= total_reported {
            complete = true;
            break;
        }
    }
    anyhow::ensure!(
        complete,
        "library sync exceeded {max_pages}-page safety cap ({} of {} items)",
        collected.len(),
        total_reported
    );
    let total = total_reported.max(collected.len());
    Ok((collected, total))
}

pub async fn refresh_items_user_data(
    api: &Api,
    session: &Session,
    generation: u64,
    scope: &CacheScope,
    item_ids: Vec<String>,
) {
    if item_ids.is_empty() || api.generation() != generation {
        return;
    }
    let (sc, ids_for_parents) = (scope.clone(), item_ids.clone());
    let parents = with_store(move |s| s.parent_ids_for_items(&sc, &ids_for_parents))
        .await
        .unwrap_or_default();
    let mut fetch_ids = Vec::new();
    for id in item_ids.into_iter().chain(parents) {
        if !id.is_empty() && !fetch_ids.contains(&id) {
            fetch_ids.push(id);
        }
    }
    for chunk in fetch_ids.chunks(50) {
        if api.generation() != generation {
            break;
        }
        let joined = chunk.join(",");
        if let Ok((items, _)) = api
            .query_items_with_session(
                session,
                generation,
                &ItemsQuery {
                    ids: Some(&joined),
                    fields: Some(FIELD_LIBRARY_SYNC),
                    ..Default::default()
                },
            )
            .await
        {
            if api.generation() != generation || items.is_empty() {
                continue;
            }
            let sc = scope.clone();
            let _ = with_store(move |s| s.upsert_items(&sc, &items, false)).await;
        }
    }
}

pub async fn apply_ws_user_data(
    api: &Api,
    session: &Session,
    generation: u64,
    scope: &CacheScope,
    updates: Vec<(String, UserDataDto)>,
) {
    let sc = scope.clone();
    let parent_ids = with_store(move |s| s.apply_user_data_updates(&sc, &updates))
        .await
        .unwrap_or_default();
    if !parent_ids.is_empty() {
        refresh_items_user_data(api, session, generation, scope, parent_ids).await;
    }
}

/// Delayed, cancellable background top-level catalog sync across visible
/// browseable libraries so local FTS5 search knows the whole library without
/// competing with startup artwork or active `mpv` playback.
pub async fn sync_catalog_background(
    api: &Api,
    session: &Session,
    generation: u64,
    library_ids: &[String],
    is_playback_active: impl Fn() -> bool + Sync,
) {
    let Ok(Ok(store)) = tokio::task::spawn_blocking(default_store).await else {
        return;
    };
    sync_catalog_background_with_store(
        &store,
        api,
        session,
        generation,
        library_ids,
        BACKGROUND_SYNC_DELAY,
        is_playback_active,
    )
    .await;
}

pub async fn sync_catalog_background_with_store(
    store: &CacheStore,
    api: &Api,
    session: &Session,
    generation: u64,
    library_ids: &[String],
    delay: Duration,
    is_playback_active: impl Fn() -> bool + Sync,
) -> usize {
    let Some(scope) = CacheScope::from_session(session) else {
        return 0;
    };
    if library_ids.is_empty() {
        return 0;
    }
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let mut synced = 0usize;
    for (idx, id) in library_ids.iter().enumerate() {
        if id.is_empty() || api.generation() != generation || is_playback_active() {
            break;
        }
        if idx > 0 {
            tokio::task::yield_now().await;
        }
        if sync_library_capped(
            store,
            api,
            session,
            generation,
            &scope,
            id,
            SyncMode::Incremental,
            BACKGROUND_SYNC_MAX_PAGES,
            &is_playback_active,
        )
        .await
        .is_ok()
        {
            synced += 1;
        }
    }
    if synced > 0 {
        let s = store.clone();
        let _ = tokio::task::spawn_blocking(move || s.checkpoint_wal()).await;
    }
    synced
}

pub(crate) fn enforce_tracked_cache_limit_in(dir: &Path, limit_mb: u32) {
    let limit_bytes = u64::from(limit_mb) * 1024 * 1024;
    if let Ok(store) = store_for_dir(dir) {
        let _ = store.reconcile_blobs_if_due(false);
        let _ = store.enforce_blob_limit_bytes(limit_bytes);
    } else {
        crate::config::enforce_cache_limit_in(dir, limit_mb);
    }
}

#[cfg(test)]
pub(crate) static CACHE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::MutexGuard;

    pub(crate) struct TestCacheEnv {
        _lock: MutexGuard<'static, ()>,
        pub(crate) root: PathBuf,
        prev_cache: Option<std::ffi::OsString>,
        prev_config: Option<std::ffi::OsString>,
        prev_size: u32,
    }

    impl TestCacheEnv {
        pub(crate) fn new(name: &str) -> Self {
            let lock = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let root = std::env::temp_dir()
                .join(format!("plenka-cache-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let env = Self {
                _lock: lock,
                prev_cache: std::env::var_os("XDG_CACHE_HOME"),
                prev_config: std::env::var_os("XDG_CONFIG_HOME"),
                prev_size: cache_size_mb(),
                root: root.clone(),
            };
            std::env::set_var("XDG_CACHE_HOME", &root);
            std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
            env
        }
    }

    impl Drop for TestCacheEnv {
        fn drop(&mut self) {
            set_cache_size_mb(self.prev_size);
            for (var, prev) in [
                ("XDG_CACHE_HOME", &self.prev_cache),
                ("XDG_CONFIG_HOME", &self.prev_config),
            ] {
                match prev {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestCacheEnv;
    use super::*;
    use crate::api::models::{MediaSourceInfo, NameIdDto, UserDataDto};
    use crate::config::{config_load_call_count, enforce_cache_limit_in};

    fn set_age_secs(path: &Path, secs: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "plenka-cache-{tag}-{}-{}",
            std::process::id(),
            NEXT_CACHE_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn dto(id: &str, name: &str, kind: &str) -> BaseItemDto {
        BaseItemDto {
            id: Some(id.into()),
            name: Some(name.into()),
            sort_name: Some(name.to_lowercase().into_boxed_str()),
            type_field: Some(kind.into()),
            ..Default::default()
        }
    }

    fn movie(id: &str, name: &str, saved: &str) -> BaseItemDto {
        let mut m = dto(id, name, "Movie");
        m.etag = Some(format!("e-{id}-{saved}").into_boxed_str());
        m.date_last_saved = Some(saved.into());
        m.overview = Some(format!("Overview for {name}").into_boxed_str());
        m.genres = Some(vec!["Sci-Fi".into()]);
        m.studios = Some(
            vec![NameIdDto {
                name: Some("A24".into()),
                id: None,
            }]
            .into(),
        );
        m
    }

    #[test]
    fn scope_isolation_detail_merge_cross_view_and_corrupt_recovery() {
        let root = temp_dir("core");
        std::fs::write(root.join(DB_FILENAME), b"corrupt").unwrap();
        let store = CacheStore::open_in(&root).unwrap();
        // Concurrent first-use opens must serialize without SQLITE_BUSY or recreation.
        let conc_root = temp_dir("concurrent-open");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let d = conc_root.clone();
                std::thread::spawn(move || {
                    if i % 2 == 0 {
                        store_for_dir(&d).unwrap()
                    } else {
                        CacheStore::open_in(&d).unwrap()
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&conc_root);
        let (alice, bob, other) = (
            CacheScope::new("https://a.test/", "alice").unwrap(),
            CacheScope::new("https://a.test", "bob").unwrap(),
            CacheScope::new("https://b.test", "alice").unwrap(),
        );
        assert!(CacheScope::new("", "alice").is_none());

        let mut detail = movie("m1", "Dune", "2025-05-01T10:00:00Z");
        detail.etag = Some("e1".into());
        detail.media_sources = Some(vec![MediaSourceInfo {
            id: Some("s1".into()),
            ..Default::default()
        }]);
        store
            .upsert_items(&alice, std::slice::from_ref(&detail), true)
            .unwrap();
        assert!(
            store.get_item(&bob, "m1").unwrap().is_none()
                && store.get_item(&other, "m1").unwrap().is_none()
        );

        let mut s_same = movie("m1", "Dune", "2025-05-01T10:00:00Z");
        s_same.etag = Some("e1".into());
        s_same.user_data = Some(UserDataDto {
            played: Some(true),
            ..Default::default()
        });
        store.upsert_items(&alice, &[s_same], false).unwrap();
        let c = store.get_item(&alice, "m1").unwrap().unwrap();
        assert!(
            c.is_detail
                && c.item.media_sources.is_some()
                && c.item.user_data.unwrap().played == Some(true)
        );

        let mut s_new = movie("m1", "Dune 4K", "2025-05-02T10:00:00Z");
        s_new.etag = Some("e2".into());
        s_new.overview = Some("".into());
        s_new.genres = Some(Vec::new());
        store.upsert_items(&alice, &[s_new], false).unwrap();
        let c2 = store.get_item(&alice, "m1").unwrap().unwrap();
        assert!(
            !c2.is_detail
                && c2.item.name.as_deref() == Some("Dune 4K")
                && c2.item.overview.as_deref() == Some("")
                && c2.item.genres.as_deref() == Some(&[][..])
                && c2.item.media_sources.is_some()
                && store
                    .search_local_items(&alice, "Sci-Fi", 5)
                    .unwrap()
                    .0
                    .is_empty()
        );

        let (series, mut season, mut ep1) = (
            dto("s1", "Severance", "Series"),
            dto("sn1", "Season 1", "Season"),
            dto("ep1", "Pilot", "Episode"),
        );
        season.series_id = Some("s1".into());
        ep1.series_id = Some("s1".into());
        ep1.season_id = Some("sn1".into());
        ep1.index_number = Some(1);
        store
            .save_series_bundle(&alice, "s1", &series, &[season], &[ep1], None)
            .unwrap();
        let parents = store
            .apply_user_data_updates(
                &alice,
                &[(
                    "ep1".into(),
                    UserDataDto {
                        played: Some(true),
                        ..Default::default()
                    },
                )],
            )
            .unwrap();
        assert!(parents.contains(&"s1".to_string()));
        assert_eq!(
            store
                .get_collection(&alice, "episodes:sn1")
                .unwrap()
                .unwrap()
                .items[0]
                .user_data
                .as_ref()
                .unwrap()
                .played,
            Some(true)
        );
        assert!(store.remove_items(&alice, &["s1".into()]).unwrap() >= 3);
        assert!(
            store.get_item(&alice, "ep1").unwrap().is_none()
                && store
                    .get_collection(&alice, "episodes:sn1")
                    .unwrap()
                    .unwrap()
                    .items
                    .is_empty()
        );
        invalidate_freshness();
        assert!(!is_fresh(
            store.get_item(&alice, "m1").unwrap().unwrap().updated_at_ms
        ));
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fts5_search_handles_all_fields_diacritics_cyrillic_and_2000_item_latency() {
        let root = temp_dir("fts5");
        let store = CacheStore::open_in(&root).unwrap();
        let scope = CacheScope::new("https://a.test", "alice").unwrap();
        let mut items: Vec<_> = (0..1998)
            .map(|i| {
                movie(
                    &format!("m-{i:04}"),
                    &format!("Catalog {i:04}"),
                    "2025-05-01T00:00:00Z",
                )
            })
            .collect();
        let mut amelie = dto("amelie", "Amélie", "Movie");
        amelie.original_title = Some("Le Fabuleux Destin d'Amélie Poulain".into());
        amelie.overview = Some("Montmartre".into());
        amelie.genres = Some(vec!["Romance".into()]);
        amelie.studios = Some(
            vec![NameIdDto {
                name: Some("Studio Ghibli".into()),
                id: None,
            }]
            .into(),
        );
        items.extend([amelie, dto("ted", "Тед Лассо", "Series")]);
        store.upsert_items(&scope, &items, false).unwrap();
        for (q, id) in [
            ("amelie", "amelie"),
            ("Poulain", "amelie"),
            ("Montmartre", "amelie"),
            ("Romance", "amelie"),
            ("Studio Ghibli", "amelie"),
            ("Тед Лас", "ted"),
        ] {
            assert_eq!(
                store.search_local_items(&scope, q, 20).unwrap().0[0]
                    .id
                    .as_deref(),
                Some(id)
            );
        }
        assert!(
            store
                .search_local_items(&scope, "\"NOT\" OR AND: * ()", 20)
                .is_ok()
                && store.search_local_items(&scope, "--- :::", 20).unwrap().1 == 0
        );
        let t0 = std::time::Instant::now();
        for _ in 0..50 {
            assert!(!store
                .search_local_items(&scope, "amelie", 50)
                .unwrap()
                .0
                .is_empty());
        }
        let avg = t0.elapsed() / 50;
        println!("[bench] FTS5 2,000-item search avg={avg:?}");
        assert!(avg < Duration::from_millis(10));
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn incremental_delta_sync_merges_reconciles_falls_back_and_never_stores_tokens() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let root = temp_dir("delta");
        let store = CacheStore::open_in(&root).unwrap();
        let initial: Vec<_> = (0..200)
            .map(|i| {
                let mut m = movie(
                    &format!("m-{i:03}"),
                    &format!("Film {i:03}"),
                    &format!("2025-05-01T10:{:02}:{:02}.0000000Z", i / 60, i % 60),
                );
                m.parent_id = Some(if i == 0 { "subfolder" } else { "lib1" }.into());
                m
            })
            .collect();
        let (mut updated, mut added) = (
            movie("m-005", "Film 005 Cut", "2025-05-02T12:00:00.0000000Z"),
            movie("m-200", "Zeta", "2025-05-02T12:05:00.0000000Z"),
        );
        updated.parent_id = Some("lib1".into());
        added.parent_id = Some("lib1".into());
        let (p_init, p_delta, p_empty, p_rec) = (
            serde_json::json!({"Items": initial, "TotalRecordCount": 200}).to_string(),
            serde_json::json!({"Items": [updated, added], "TotalRecordCount": 2}).to_string(),
            r#"{"Items":[],"TotalRecordCount":0}"#.to_string(),
            serde_json::json!({"Items": &initial[1..], "TotalRecordCount": 199}).to_string(),
        );
        let token = "secret-token-must-never-appear-in-sqlite";
        runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (a, b, c, d) = (p_init.clone(), p_delta.clone(), p_empty.clone(), p_rec.clone());
            let srv = tokio::spawn(async move {
                for step in 0..6 {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut buf = Vec::new();
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") { buf.push(sock.read_u8().await.unwrap()); }
                    let target = String::from_utf8(buf).unwrap().lines().next().unwrap().split_whitespace().nth(1).unwrap().to_string();
                    assert!(!target.contains(token));
                    let q: HashMap<_, _> = reqwest::Url::parse(&format!("http://t{target}")).unwrap().query_pairs().into_owned().collect();
                    let (st, body) = match step {
                        0 => { assert!(!q.contains_key("MinDateLastSaved")); ("200 OK", a.as_str()) }
                        1 => { assert_eq!(q.get("MinDateLastSaved").map(String::as_str), Some("2025-05-01T10:03:19.0000000Z")); ("200 OK", b.as_str()) }
                        2 => { assert_eq!(q.get("MinDateLastSaved").map(String::as_str), Some("2025-05-02T12:05:00.0000000Z")); ("200 OK", c.as_str()) }
                        3 => { assert!(!q.contains_key("MinDateLastSaved")); ("200 OK", d.as_str()) }
                        4 => { assert!(q.contains_key("MinDateLastSaved")); ("400 Bad Request", "") }
                        _ => { assert!(!q.contains_key("MinDateLastSaved")); ("200 OK", d.as_str()) }
                    };
                    sock.write_all(format!("HTTP/1.1 {st}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            });
            let (api, _) = Api::new(crate::api::Client::new(&base, "dev".into()));
            let mut s = api.snapshot();
            s.user_id = Some("alice".into());
            s.token = Some(token.into());
            api.set_session(s);
            let (session, gen) = api.snapshot_with_generation();
            let scope = CacheScope::from_session(&session).unwrap();
            let r1 = sync_library_with_store(&store, &api, &session, gen, &scope, "lib1", SyncMode::Incremental).await.unwrap();
            assert!(!r1.used_incremental && r1.fetched_count == 200 && r1.items.len() == 200);
            let r2 = sync_library_with_store(&store, &api, &session, gen, &scope, "lib1", SyncMode::Incremental).await.unwrap();
            assert!(r2.used_incremental && r2.fetched_count == 2 && r2.items.len() == 201 && store.search_local_items(&scope, "Zeta", 5).unwrap().0[0].id.as_deref() == Some("m-200"));
            let r3 = sync_library_with_store(&store, &api, &session, gen, &scope, "lib1", SyncMode::Incremental).await.unwrap();
            assert!(r3.used_incremental && r3.fetched_count == 0 && r3.items.len() == 201);
            // Seed a stale boxset referencing m-000; full reconcile of lib1 must still purge m-000.
            store.save_bundle(&scope, &[], &[("library:boxset-stale", &initial[..1])]).unwrap();
            let r4 = sync_library_with_store(&store, &api, &session, gen, &scope, "lib1", SyncMode::FullReconcile).await.unwrap();
            assert!(
                !r4.used_incremental
                    && r4.items.len() == 199
                    && store.get_item(&scope, "m-000").unwrap().is_none()
                    && store.search_local_items(&scope, "Film 000", 5).unwrap().0.is_empty()
                    && store.get_collection(&scope, "library:boxset-stale").unwrap().unwrap().items.is_empty()
            );
            let r5 = sync_library_with_store(&store, &api, &session, gen, &scope, "lib1", SyncMode::Incremental).await.unwrap();
            assert!(!r5.used_incremental && r5.items.len() == 199);
            srv.await.unwrap();
            // Safety cap error: never commit a truncated page snapshot.
            let cap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let cap_base = format!("http://{}", cap_listener.local_addr().unwrap());
            let page500: Vec<_> = (0..500)
                .map(|i| movie(&format!("p-{i}"), &format!("P {i}"), "2025-05-01T00:00:00Z"))
                .collect();
            let p_cap = serde_json::json!({"Items": page500, "TotalRecordCount": 900}).to_string();
            let cap_srv = tokio::spawn(async move {
                let (mut sock, _) = cap_listener.accept().await.unwrap();
                let mut buf = Vec::new();
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") { buf.push(sock.read_u8().await.unwrap()); }
                sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p_cap}", p_cap.len()).as_bytes()).await.unwrap();
            });
            let (cap_api, _) = Api::new(crate::api::Client::new(&cap_base, "dev".into()));
            let mut cs = cap_api.snapshot();
            cs.user_id = Some("alice".into());
            cs.token = Some("tok".into());
            cap_api.set_session(cs);
            let (csess, cgen) = cap_api.snapshot_with_generation();
            assert!(fetch_library_pages(&cap_api, &csess, cgen, "lib1", None, 1, &|| false).await.is_err());
            cap_srv.await.unwrap();
            println!("[bench] delta sync: full={}B -> delta={}B ({:.1}% smaller) -> unchanged={}B", p_init.len(), p_delta.len(), (1.0 - p_delta.len() as f64 / p_init.len() as f64) * 100.0, p_empty.len());
        });
        for ext in ["", "-wal", "-shm"] {
            if let Ok(raw) = std::fs::read(root.join(format!("{DB_FILENAME}{ext}"))) {
                assert!(!raw.windows(token.len()).any(|w| w == token.as_bytes()));
            }
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tracked_o1_eviction_lru_reconcile_and_2000_file_benchmark() {
        let (root_walk, root_sql) = (temp_dir("walk-2000"), temp_dir("sql-2000"));
        let (img_walk, img_sql) = (root_walk.join("images"), root_sql.join("images"));
        std::fs::create_dir_all(&img_walk).unwrap();
        std::fs::create_dir_all(&img_sql).unwrap();
        std::fs::create_dir_all(root_sql.join("libraries")).unwrap();
        let store = CacheStore::open_in(&root_sql).unwrap();
        let payload = vec![0xABu8; 4096];
        for i in 0..2000usize {
            let name = format!("f-{i:04}.img");
            std::fs::write(img_walk.join(&name), &payload).unwrap();
            std::fs::write(img_sql.join(&name), &payload).unwrap();
            store
                .touch_blob(&img_sql.join(&name), Some(4096), 1_000_000 + i as i64)
                .unwrap();
        }
        store
            .touch_blob(&img_sql.join("f-0000.img"), None, 9_000_000)
            .unwrap();
        let t_wu = std::time::Instant::now();
        crate::config::enforce_cache_limit_in(&root_walk, 16);
        let walk_under = t_wu.elapsed();
        let t_su = std::time::Instant::now();
        assert_eq!(
            store.enforce_blob_limit_bytes(16 * 1024 * 1024).unwrap().0,
            0
        );
        let sql_under = t_su.elapsed();
        let t_wo = std::time::Instant::now();
        crate::config::enforce_cache_limit_in(&root_walk, 7);
        let walk_over = t_wo.elapsed();
        let t_so = std::time::Instant::now();
        let (evicted, remaining) = store.enforce_blob_limit_bytes(7 * 1024 * 1024).unwrap();
        let sql_over = t_so.elapsed();
        assert!(
            evicted >= 200
                && remaining <= 7 * 1024 * 1024
                && img_sql.join("f-0000.img").exists()
                && !img_sql.join("f-0001.img").exists()
                && root_sql.join(DB_FILENAME).exists()
        );
        assert!(
            store.reconcile_blobs_if_due(false).unwrap()
                && !root_sql.join("libraries").exists()
                && !store.reconcile_blobs_if_due(false).unwrap()
        );
        // Concurrent blob replacement + eviction keeps blob_stats exact with zero untracked files.
        let s_w = store.clone();
        let d_w = img_sql.clone();
        let writer_t = std::thread::spawn(move || {
            for i in 0..40usize {
                write_atomic_with_store(
                    &d_w.join(format!("race-{}.img", i % 10)),
                    &vec![1u8; 8192],
                    Some(&s_w),
                )
                .unwrap();
            }
        });
        for _ in 0..20 {
            let _ = store.enforce_blob_limit_bytes(7 * 1024 * 1024).unwrap();
        }
        writer_t.join().unwrap();
        let conn = store.inner.reader.lock().unwrap();
        let (sum_b, cnt): (i64, i64) = conn
            .query_row(
                "SELECT COALESCE(SUM(size_bytes),0), COUNT(*) FROM blob_files",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (st_b, st_c): (i64, i64) = conn
            .query_row(
                "SELECT total_bytes, file_count FROM blob_stats WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        drop(conn);
        assert_eq!((sum_b, cnt), (st_b, st_c));
        println!("[bench] 2,000-file eviction: under walk={walk_under:?} vs O(1)={sql_under:?}; over walk={walk_over:?} vs O(evicted)={sql_over:?}");
        drop(store);
        let _ = std::fs::remove_dir_all(&root_walk);
        let _ = std::fs::remove_dir_all(&root_sql);
    }

    #[test]
    fn background_catalog_sync_respects_delta_cap_generation_and_active_playback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let root = temp_dir("bg-catalog");
        let store = CacheStore::open_in(&root).unwrap();
        let mut m1 = movie("m1", "Arrival", "2025-05-01T10:00:00.0000000Z");
        m1.parent_id = Some("lib1".into());
        let mut s1 = dto("s1", "Andor", "Series");
        s1.date_last_saved = Some("2025-05-01T11:00:00.0000000Z".into());
        s1.parent_id = Some("lib2".into());
        let mut m2 = movie("m2", "Blade Runner", "2025-05-02T10:00:00.0000000Z");
        m2.parent_id = Some("lib1".into());
        let b_lib1 = serde_json::json!({"Items": [m1], "TotalRecordCount": 1}).to_string();
        let b_huge = serde_json::json!({"Items": [movie("h1", "Huge", "2025-05-01T00:00:00Z")], "TotalRecordCount": 6000}).to_string();
        let b_lib2 = serde_json::json!({"Items": [s1], "TotalRecordCount": 1}).to_string();
        let b_delta = serde_json::json!({"Items": [m2], "TotalRecordCount": 1}).to_string();
        let hits = Arc::new(AtomicU32::new(0));
        runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (h, l1, huge, l2, d1) = (hits.clone(), b_lib1, b_huge, b_lib2, b_delta);
            let srv = tokio::spawn(async move {
                for step in 0..4 {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    h.fetch_add(1, Ordering::SeqCst);
                    let mut buf = Vec::new();
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        buf.push(sock.read_u8().await.unwrap());
                    }
                    let target = String::from_utf8(buf)
                        .unwrap()
                        .lines()
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_string();
                    let q: HashMap<_, _> = reqwest::Url::parse(&format!("http://t{target}"))
                        .unwrap()
                        .query_pairs()
                        .into_owned()
                        .collect();
                    let body = match step {
                        0 => {
                            assert_eq!(q.get("ParentId").map(String::as_str), Some("lib1"));
                            assert!(!q.contains_key("MinDateLastSaved"));
                            l1.as_str()
                        }
                        1 => {
                            assert_eq!(q.get("ParentId").map(String::as_str), Some("huge"));
                            huge.as_str()
                        }
                        2 => {
                            assert_eq!(q.get("ParentId").map(String::as_str), Some("lib2"));
                            l2.as_str()
                        }
                        _ => {
                            assert_eq!(q.get("ParentId").map(String::as_str), Some("lib1"));
                            assert_eq!(
                                q.get("MinDateLastSaved").map(String::as_str),
                                Some("2025-05-01T10:00:00.0000000Z")
                            );
                            d1.as_str()
                        }
                    };
                    sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            });
            let (api, _) = Api::new(crate::api::Client::new(&base, "dev".into()));
            let mut s = api.snapshot();
            s.user_id = Some("alice".into());
            s.token = Some("tok".into());
            api.set_session(s.clone());
            let (session, gen) = api.snapshot_with_generation();
            let scope = CacheScope::from_session(&session).unwrap();
            let ids = vec!["lib1".into(), "huge".into(), "lib2".into()];

            // Active mpv skips completely (0 HTTP requests).
            assert_eq!(
                sync_catalog_background_with_store(&store, &api, &session, gen, &ids, Duration::ZERO, || true).await,
                0
            );
            assert_eq!(hits.load(Ordering::SeqCst), 0);

            // Syncs lib1 and lib2, skips >5,000-item huge library without committing it.
            assert_eq!(
                sync_catalog_background_with_store(&store, &api, &session, gen, &ids, Duration::ZERO, || false).await,
                2
            );
            assert!(
                store.get_collection(&scope, "library:huge").unwrap().is_none()
                    && store.search_local_items(&scope, "Andor", 5).unwrap().0[0].id.as_deref() == Some("s1")
            );

            // Second run issues MinDateLastSaved delta on lib1; switching generation stops before lib2.
            let api_bump = api.clone();
            let s_bump = s.clone();
            let h_check = hits.clone();
            assert_eq!(
                sync_catalog_background_with_store(
                    &store,
                    &api,
                    &session,
                    gen,
                    &["lib1".into(), "lib2".into()],
                    Duration::ZERO,
                    move || {
                        if h_check.load(Ordering::SeqCst) >= 4 {
                            api_bump.set_session(s_bump.clone());
                        }
                        false
                    },
                )
                .await,
                1
            );
            assert_eq!(
                store.search_local_items(&scope, "Blade Runner", 5).unwrap().0[0].id.as_deref(),
                Some("m2")
            );
            // Stale generation skips completely (0 additional HTTP requests).
            assert_eq!(
                sync_catalog_background_with_store(&store, &api, &session, gen, &ids, Duration::ZERO, || false).await,
                0
            );
            assert_eq!(hits.load(Ordering::SeqCst), 4);
            srv.await.unwrap();
        });
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writes_skip_config_reads_and_reads_refresh_lru_eviction() {
        let env = TestCacheEnv::new("lru-no-config");
        set_cache_size_mb(128);
        let scope_a = CacheScope::new("https://server-a.test/", "alice").unwrap();
        let scope_b = CacheScope::new("https://server-a.test", "bob").unwrap();
        let loads_before = config_load_call_count();

        let hot_img = scope_a.path("images", &["hot"], "img");
        let cold_img = scope_a.path("images", &["cold"], "img");

        runtime().block_on(async {
            write_bytes(
                &scope_a,
                "images",
                &["item1", "Primary", "tag1", "360"],
                "img",
                Bytes::from_static(&[1, 2, 3]),
            )
            .await;
            assert_eq!(
                read_bytes(
                    &scope_a,
                    "images",
                    &["item1", "Primary", "tag1", "360"],
                    "img"
                )
                .await,
                Some(Bytes::from_static(&[1, 2, 3]))
            );
            assert_eq!(
                read_bytes(
                    &scope_b,
                    "images",
                    &["item1", "Primary", "tag1", "360"],
                    "img"
                )
                .await,
                None
            );

            let chunk = vec![b'x'; 700 * 1024];
            write_bytes(&scope_a, "images", &["hot"], "img", chunk.clone()).await;
            write_bytes(&scope_a, "images", &["cold"], "img", chunk).await;
            set_age_secs(&hot_img, 600);
            set_age_secs(&cold_img, 300);
            assert!(read_bytes(&scope_a, "images", &["hot"], "img")
                .await
                .is_some());
        });
        enforce_cache_limit_in(&cache_dir(), 1);
        assert!(hot_img.exists() && !cold_img.exists());
        assert_eq!(config_load_call_count(), loads_before);
        assert!(!env.root.join("config/plenka/config.json").exists());
    }
}
