use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use bytes::Bytes;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::api::Session;
use crate::config::{cache_dir, cache_key, enforce_cache_limit, StoredConfig};
use crate::ui::runtime;

/// Account/server identity that isolates disk cache entries across logins.
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// Read raw bytes from a scoped cache path on Tokio's blocking pool.
pub async fn read_bytes(
    scope: &CacheScope,
    namespace: &str,
    key_parts: &[&str],
    ext: &str,
) -> Option<Bytes> {
    let path = scope.path(namespace, key_parts, ext);
    tokio::task::spawn_blocking(move || std::fs::read(path).ok().map(Bytes::from))
        .await
        .ok()
        .flatten()
}

/// Write raw bytes atomically to a scoped cache path on Tokio's blocking pool
/// and schedule a debounced cache eviction pass.
pub async fn write_bytes(
    scope: &CacheScope,
    namespace: &str,
    key_parts: &[&str],
    ext: &str,
    bytes: Bytes,
) {
    let path = scope.path(namespace, key_parts, ext);
    let limit = tokio::task::spawn_blocking(move || {
        let _ = write_atomic(&path, &bytes);
        StoredConfig::load().cache_size_mb
    })
    .await
    .ok();
    if let Some(limit_mb) = limit {
        schedule_cache_eviction(limit_mb);
    }
}

/// Read a scoped JSON cache entry on Tokio's blocking pool, verifying that
/// the stored `(server_url, user_id)` matches `scope`.
pub async fn read_json<T>(scope: &CacheScope, namespace: &str, key_parts: &[&str]) -> Option<T>
where
    T: DeserializeOwned + Send + 'static,
{
    let path = scope.path(namespace, key_parts, "json");
    let expected_server = scope.server_url.clone();
    let expected_user = scope.user_id.clone();
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(path).ok()?;
        let entry: ScopedPayload<T> = serde_json::from_slice(&bytes).ok()?;
        (entry.server_url == expected_server && entry.user_id == expected_user)
            .then_some(entry.value)
    })
    .await
    .ok()
    .flatten()
}

/// Write a scoped JSON cache entry atomically on Tokio's blocking pool and
/// schedule a debounced cache eviction pass.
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
    let limit = tokio::task::spawn_blocking(move || {
        if let Ok(bytes) = serde_json::to_vec(&entry) {
            let _ = write_atomic(&path, &bytes);
        }
        StoredConfig::load().cache_size_mb
    })
    .await
    .ok();
    if let Some(limit_mb) = limit {
        schedule_cache_eviction(limit_mb);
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
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn scoped_cache_isolates_accounts_and_servers() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root =
            std::env::temp_dir().join(format!("jellyfin-ui-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let prev = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", &root);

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

        match prev {
            Some(val) => std::env::set_var("XDG_CACHE_HOME", val),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
