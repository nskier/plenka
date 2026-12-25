use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::api::Session;
use crate::config::{cache_dir, cache_key, enforce_cache_limit, DEFAULT_CACHE_SIZE_MB};
use crate::ui::runtime;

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

#[derive(Serialize, Deserialize)]
struct ScopedPayload<T> {
    server_url: String,
    user_id: String,
    value: T,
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

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing cache parent directory"))?;
    std::fs::create_dir_all(dir)?;
    let id = NEXT_CACHE_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp.{}.{id}", std::process::id()));
    let write_res = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        std::fs::rename(&tmp, path)?;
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
    let path = scope.path(namespace, key_parts, ext);
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&path).ok()?;
        touch_mtime(&path);
        Some(Bytes::from(bytes))
    })
    .await
    .ok()
    .flatten()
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
    let path = scope.path(namespace, key_parts, ext);
    let wrote = tokio::task::spawn_blocking(move || write_atomic(&path, bytes.as_ref()).is_ok())
        .await
        .unwrap_or(false);
    if wrote {
        schedule_cache_eviction(cache_size_mb());
    }
}

/// Read a scoped JSON cache entry on Tokio's blocking pool, verifying that
/// the stored `(server_url, user_id)` matches `scope` and updating `mtime`
/// on valid hits for true LRU eviction.
pub async fn read_json<T>(scope: &CacheScope, namespace: &str, key_parts: &[&str]) -> Option<T>
where
    T: DeserializeOwned + Send + 'static,
{
    let path = scope.path(namespace, key_parts, "json");
    let expected_server = scope.server_url.clone();
    let expected_user = scope.user_id.clone();
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&path).ok()?;
        let entry: ScopedPayload<T> = serde_json::from_slice(&bytes).ok()?;
        if entry.server_url == expected_server && entry.user_id == expected_user {
            touch_mtime(&path);
            Some(entry.value)
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten()
}

/// Write a scoped JSON cache entry atomically on Tokio's blocking pool and
/// schedule a debounced cache eviction pass using the in-memory size cap.
pub async fn write_json<T>(scope: &CacheScope, namespace: &str, key_parts: &[&str], value: T)
where
    T: Serialize + Send + 'static,
{
    let path = scope.path(namespace, key_parts, "json");
    let entry = ScopedPayload {
        server_url: scope.server_url.clone(),
        user_id: scope.user_id.clone(),
        value,
    };
    let wrote = tokio::task::spawn_blocking(move || {
        serde_json::to_vec(&entry)
            .ok()
            .is_some_and(|bytes| write_atomic(&path, &bytes).is_ok())
    })
    .await
    .unwrap_or(false);
    if wrote {
        schedule_cache_eviction(cache_size_mb());
    }
}

/// List all valid JSON entries under `scope`'s namespace directory, ignoring
/// any files that do not belong to `scope`.
pub async fn list_json<T>(scope: &CacheScope, namespace: &str) -> Vec<T>
where
    T: DeserializeOwned + Send + 'static,
{
    let dir = scope.account_dir(namespace);
    let expected_server = scope.server_url.clone();
    let expected_user = scope.user_id.clone();
    tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(payload) = serde_json::from_slice::<ScopedPayload<T>>(&bytes) else {
                continue;
            };
            if payload.server_url == expected_server && payload.user_id == expected_user {
                out.push(payload.value);
            }
        }
        out
    })
    .await
    .unwrap_or_default()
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
    use crate::config::{config_load_call_count, enforce_cache_limit_in};

    fn set_age_secs(path: &Path, secs: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn scoped_cache_isolates_accounts_and_servers() {
        let _env = TestCacheEnv::new("scoped");
        let scope_a = CacheScope::new("https://server-a.test/", "alice").unwrap();
        let scope_b = CacheScope::new("https://server-a.test", "bob").unwrap();
        let scope_c = CacheScope::new("https://server-b.test", "alice").unwrap();

        assert_ne!(
            scope_a.account_dir("libraries"),
            scope_b.account_dir("libraries")
        );
        assert_ne!(
            scope_a.account_dir("libraries"),
            scope_c.account_dir("libraries")
        );
        assert!(CacheScope::new("", "alice").is_none());
        assert!(CacheScope::new("https://server-a.test", "").is_none());

        runtime().block_on(async {
            write_json(&scope_a, "libraries", &["lib1"], vec!["item-a".to_string()]).await;
            let hit: Option<Vec<String>> = read_json(&scope_a, "libraries", &["lib1"]).await;
            assert_eq!(hit, Some(vec!["item-a".to_string()]));

            let miss_user: Option<Vec<String>> = read_json(&scope_b, "libraries", &["lib1"]).await;
            assert_eq!(miss_user, None);

            let miss_server: Option<Vec<String>> =
                read_json(&scope_c, "libraries", &["lib1"]).await;
            assert_eq!(miss_server, None);

            let listed_a: Vec<Vec<String>> = list_json(&scope_a, "libraries").await;
            let listed_b: Vec<Vec<String>> = list_json(&scope_b, "libraries").await;
            assert_eq!(listed_a, vec![vec!["item-a".to_string()]]);
            assert!(listed_b.is_empty());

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
        });
    }

    #[test]
    fn writes_skip_config_reads_and_reads_refresh_lru_eviction() {
        let env = TestCacheEnv::new("lru-no-config");
        set_cache_size_mb(128);
        let scope = CacheScope::new("https://server-a.test", "alice").unwrap();
        let loads_before = config_load_call_count();

        let hot_img = scope.path("images", &["hot"], "img");
        let cold_img = scope.path("images", &["cold"], "img");
        let hot_json = scope.path("details", &["hot"], "json");
        let cold_json = scope.path("details", &["cold"], "json");

        runtime().block_on(async {
            let chunk = vec![b'x'; 700 * 1024];
            write_bytes(&scope, "images", &["hot"], "img", chunk.clone()).await;
            write_bytes(&scope, "images", &["cold"], "img", chunk).await;
            set_age_secs(&hot_img, 600);
            set_age_secs(&cold_img, 300);
            assert!(read_bytes(&scope, "images", &["hot"], "img")
                .await
                .is_some());
        });
        enforce_cache_limit_in(&cache_dir(), 1);
        assert!(hot_img.exists() && !cold_img.exists());
        let _ = std::fs::remove_file(&hot_img);

        runtime().block_on(async {
            let text = "a".repeat(700 * 1024);
            write_json(&scope, "details", &["hot"], text.clone()).await;
            write_json(&scope, "details", &["cold"], text).await;
            set_age_secs(&hot_json, 600);
            set_age_secs(&cold_json, 300);
            assert!(read_json::<String>(&scope, "details", &["hot"])
                .await
                .is_some());
        });
        enforce_cache_limit_in(&cache_dir(), 1);
        assert!(hot_json.exists() && !cold_json.exists());

        assert_eq!(config_load_call_count(), loads_before);
        assert!(!env.root.join("config/plenka/config.json").exists());
    }
}
