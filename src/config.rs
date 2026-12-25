use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "plenka";
pub const CLIENT_NAME: &str = "Plenka";
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEVICE_NAME: &str = "Local machine";

const LEGACY_APP_NAME: &str = "jellyfin-mpv";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedAccount {
    pub username: String,
    pub user_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedServer {
    pub url: String,
    pub name: String,
    pub id: Option<String>,
    #[serde(default)]
    pub accounts: Vec<SavedAccount>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredConfig {
    #[serde(default)]
    pub servers: Vec<SavedServer>,
    pub server_url: Option<String>,
    pub server_name: Option<String>,
    pub server_id: Option<String>,
    pub username: Option<String>,
    pub user_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub library_order: Vec<String>,
    #[serde(default)]
    pub hidden_libraries: Vec<String>,
    #[serde(default)]
    pub home_section_order: Vec<String>,
    #[serde(default)]
    pub hidden_home_sections: Vec<String>,
    #[serde(default = "default_cache_size_mb")]
    pub cache_size_mb: u32,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub use_episode_images: bool,
    #[serde(default)]
    pub play_whole_series: bool,
    #[serde(default, alias = "editorial_ui")]
    pub immersive_ui: bool,
}

pub const DEFAULT_CACHE_SIZE_MB: u32 = 256;

fn default_cache_size_mb() -> u32 {
    DEFAULT_CACHE_SIZE_MB
}

fn default_theme() -> String {
    "system".to_string()
}

impl Default for StoredConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            server_url: None,
            server_name: None,
            server_id: None,
            username: None,
            user_id: None,
            device_id: None,
            library_order: Vec::new(),
            hidden_libraries: Vec::new(),
            home_section_order: Vec::new(),
            hidden_home_sections: Vec::new(),
            cache_size_mb: DEFAULT_CACHE_SIZE_MB,
            theme: "system".to_string(),
            use_episode_images: false,
            play_whole_series: false,
            immersive_ui: false,
        }
    }
}

/// Where a stored credential was loaded from, used to avoid redundant disk and
/// keyring rewrites on auto-login while preserving the dual-storage invariant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenOrigin {
    CurrentFallback,
    NeedsPersist,
}

impl StoredConfig {
    pub fn remember_server(&mut self, mut server: SavedServer) {
        server.url = server.url.trim_end_matches('/').to_string();
        if let Some(existing) = self.servers.iter_mut().find(|s| s.url == server.url) {
            existing.name = server.name;
            existing.id = server.id;
            for account in server.accounts {
                if let Some(old) = existing
                    .accounts
                    .iter_mut()
                    .find(|a| a.user_id == account.user_id)
                {
                    *old = account;
                } else {
                    existing.accounts.push(account);
                }
            }
        } else {
            self.servers.push(server);
        }
    }

    pub fn account_config(&self, server: &SavedServer, account: &SavedAccount) -> Self {
        let mut config = self.clone();
        config.server_url = Some(server.url.clone());
        config.server_name = Some(server.name.clone());
        config.server_id = server.id.clone();
        config.username = Some(account.username.clone());
        config.user_id = Some(account.user_id.clone());
        config
    }

    fn migrate_account(&mut self) {
        let Some(url) = self.server_url.as_ref().filter(|url| !url.is_empty()) else {
            return;
        };
        let accounts = match (&self.username, &self.user_id) {
            (Some(username), Some(user_id)) if !username.is_empty() && !user_id.is_empty() => {
                vec![SavedAccount {
                    username: username.clone(),
                    user_id: user_id.clone(),
                }]
            }
            _ => Vec::new(),
        };
        self.remember_server(SavedServer {
            url: url.clone(),
            name: self.server_name.clone().unwrap_or_else(|| url.clone()),
            id: self.server_id.clone(),
            accounts,
        });
    }

    /// A stable per-install device id persisted in the config.
    pub fn device_id(&self) -> String {
        if let Some(id) = &self.device_id {
            if !id.is_empty() {
                return id.clone();
            }
        }
        static FALLBACK_DEVICE_ID: OnceLock<String> = OnceLock::new();
        FALLBACK_DEVICE_ID.get_or_init(generate_device_id).clone()
    }
}

static DEVICE_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn generate_device_id() -> String {
    let mut bytes = [0u8; 16];
    let filled_from_urandom = fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !filled_from_urandom {
        // Fallback entropy when /dev/urandom is unavailable.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = DEVICE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        let hi = (nanos as u64) ^ pid.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15;
        let lo = ((nanos >> 64) as u64) ^ seq.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bytes[..8].copy_from_slice(&hi.to_be_bytes());
        bytes[8..].copy_from_slice(&lo.to_be_bytes());
    }
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("plenka-{hex}")
}

fn resolve_xdg_dir_for(app_name: &str, var: &str, home_subdir: &str) -> Option<PathBuf> {
    if let Some(val) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(val);
        if path.is_absolute() {
            return Some(path.join(app_name));
        }
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    let home_path = PathBuf::from(home);
    if !home_path.is_absolute() {
        return None;
    }
    Some(home_path.join(home_subdir).join(app_name))
}

fn resolve_xdg_dir(var: &str, home_subdir: &str) -> Option<PathBuf> {
    resolve_xdg_dir_for(APP_NAME, var, home_subdir)
}

fn resolve_config_dir() -> Option<PathBuf> {
    resolve_xdg_dir("XDG_CONFIG_HOME", ".config")
}

fn resolve_legacy_config_dir() -> Option<PathBuf> {
    resolve_xdg_dir_for(LEGACY_APP_NAME, "XDG_CONFIG_HOME", ".config")
}

fn resolve_cache_dir() -> Option<PathBuf> {
    resolve_xdg_dir("XDG_CACHE_HOME", ".cache")
}

fn fallback_temp_dir(kind: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!("{APP_NAME}-fallback"))
        .join(kind)
}

pub fn config_dir() -> PathBuf {
    resolve_config_dir().unwrap_or_else(|| fallback_temp_dir("config"))
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn cache_dir() -> PathBuf {
    resolve_cache_dir().unwrap_or_else(|| fallback_temp_dir("cache"))
}

pub fn cache_key(parts: &[&str]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for part in parts {
        for byte in part.bytes().chain(std::iter::once(0)) {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{hash:016x}")
}

const CACHE_EVICT_DEBOUNCE: Duration = Duration::from_secs(2);
static CACHE_EVICT_STATE: Mutex<Option<(PathBuf, u32, Instant)>> = Mutex::new(None);

pub fn enforce_cache_limit(limit_mb: u32) {
    let Some(dir) = resolve_cache_dir() else {
        return;
    };
    let Ok(mut guard) = CACHE_EVICT_STATE.try_lock() else {
        // Another eviction pass is already running.
        return;
    };
    let now = Instant::now();
    if let Some((prev_dir, prev_limit, prev_at)) = guard.as_ref() {
        if prev_dir == &dir
            && limit_mb >= *prev_limit
            && now.saturating_duration_since(*prev_at) < CACHE_EVICT_DEBOUNCE
        {
            return;
        }
    }
    crate::ui::cache::enforce_tracked_cache_limit_in(&dir, limit_mb);
    *guard = Some((dir, limit_mb, Instant::now()));
}

pub(crate) fn is_protected_cache_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.starts_with(".tmp.")
        || name.ends_with(".sqlite3")
        || name.ends_with(".sqlite3-wal")
        || name.ends_with(".sqlite3-shm")
        || name.ends_with(".sqlite3-journal")
}

pub(crate) fn enforce_cache_limit_in(dir: &Path, limit_mb: u32) {
    let limit = u64::from(limit_mb) * 1024 * 1024;
    let mut files = Vec::new();
    collect_cache_files(dir, &mut files);
    let mut total = files.iter().map(|(_, size, _)| *size).sum::<u64>();
    if total <= limit {
        return;
    }
    files.sort_by_key(|(_, _, modified)| *modified);
    for (path, size, _) in files {
        if total <= limit {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

pub(crate) fn collect_cache_files(dir: &Path, files: &mut Vec<(PathBuf, u64, SystemTime)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            collect_cache_files(&path, files);
        } else if metadata.is_file() && !is_protected_cache_file(&path) {
            files.push((
                path,
                metadata.len(),
                metadata.modified().unwrap_or(UNIX_EPOCH),
            ));
        }
    }
}

/// The keyring service/username used to store the access token.
fn token_keyring_for(app_name: &str, server_url: &str, username: Option<&str>) -> String {
    format!(
        "{app_name}:{}@{}",
        username.unwrap_or_default(),
        server_url.trim_end_matches('/')
    )
}

fn token_keyring(server_url: &str, username: Option<&str>) -> String {
    token_keyring_for(APP_NAME, server_url, username)
}

fn legacy_token_keyring(server_url: &str, username: Option<&str>) -> String {
    token_keyring_for(LEGACY_APP_NAME, server_url, username)
}

#[derive(Debug, Serialize, Deserialize)]
struct FallbackToken {
    identity: String,
    token: String,
}

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn atomic_write_file(
    destination: &Path,
    temp_prefix: &str,
    contents: &[u8],
    unix_mode: Option<u32>,
) -> Result<()> {
    let dir = destination
        .parent()
        .context("missing destination directory")?;
    loop {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp_path = dir.join(format!("{temp_prefix}.{}.{id}.tmp", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = unix_mode;
        match options.open(&temp_path) {
            Ok(mut file) => {
                let result = (|| {
                    file.write_all(contents).context("writing temp file")?;
                    file.sync_all().context("syncing temp file")?;
                    fs::rename(&temp_path, destination).context("installing file")?;
                    Ok::<(), anyhow::Error>(())
                })();
                if result.is_err() {
                    let _ = fs::remove_file(&temp_path);
                }
                return result;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("opening temp file"),
        }
    }
}

fn token_path_in(config_dir: &Path, identity: &str) -> PathBuf {
    config_dir
        .join("tokens")
        .join(format!("{}.json", cache_key(&[identity])))
}

fn read_fallback_token(path: &Path, identity: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let fallback: FallbackToken = serde_json::from_str(&text).ok()?;
    (fallback.identity == identity && !fallback.token.is_empty()).then_some(fallback.token)
}

fn store_fallback_token(config_dir: &Path, identity: String, token: &str) -> Result<()> {
    let destination = token_path_in(config_dir, &identity);
    let dir = destination.parent().context("missing token directory")?;
    fs::create_dir_all(dir).context("creating token dir")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .context("setting token directory permissions")?;
    }
    let contents = serde_json::to_vec(&FallbackToken {
        identity,
        token: token.to_string(),
    })
    .context("serializing fallback token")?;
    atomic_write_file(&destination, "token", &contents, Some(0o600))
}

#[cfg(test)]
static CONFIG_LOAD_CALL_COUNT: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) fn config_load_call_count() -> u64 {
    CONFIG_LOAD_CALL_COUNT.load(Ordering::Relaxed)
}

impl StoredConfig {
    pub fn load() -> Self {
        #[cfg(test)]
        CONFIG_LOAD_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
        let Some(dir) = resolve_config_dir() else {
            return Self::default();
        };
        let path = dir.join("config.json");
        match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(mut config) => {
                    config.migrate_account();
                    if config.device_id.as_deref().is_none_or(str::is_empty) {
                        config.device_id = Some(generate_device_id());
                        if let Err(err) = config.save() {
                            eprintln!("failed to persist generated device_id: {err:#}");
                        }
                    }
                    config
                }
                Err(err) => {
                    // Preserve the corrupt file rather than overwriting it.
                    eprintln!(
                        "failed to parse config file {}: {err}; using defaults",
                        path.display()
                    );
                    Self::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(legacy_dir) = resolve_legacy_config_dir() {
                    if let Ok(text) = fs::read_to_string(legacy_dir.join("config.json")) {
                        if let Ok(mut config) = serde_json::from_str::<Self>(&text) {
                            config.migrate_account();
                            if config.device_id.as_deref().is_none_or(str::is_empty) {
                                config.device_id = Some(generate_device_id());
                            }
                            if let Err(save_err) = config.save() {
                                eprintln!("failed to persist migrated config: {save_err:#}");
                            }
                            return config;
                        }
                    }
                }
                let config = Self {
                    device_id: Some(generate_device_id()),
                    ..Self::default()
                };
                if let Err(save_err) = config.save() {
                    eprintln!("failed to persist initial config: {save_err:#}");
                }
                config
            }
            Err(err) => {
                eprintln!(
                    "failed to read config file {}: {err}; using defaults",
                    path.display()
                );
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = resolve_config_dir().context(
            "cannot determine config directory: neither XDG_CONFIG_HOME nor HOME is set",
        )?;
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating config dir {}", dir.display()))?;
        let mut to_save = self.clone();
        if to_save.device_id.as_deref().is_none_or(str::is_empty) {
            to_save.device_id = Some(generate_device_id());
        }
        let contents = serde_json::to_vec_pretty(&to_save).context("serializing config")?;
        atomic_write_file(&dir.join("config.json"), "config", &contents, None)
            .context("writing config file")
    }

    /// Store the token in both the OS keyring and a 0600 fallback file.
    pub fn store_token(&self, token: &str, skip_keyring: bool) -> Result<()> {
        anyhow::ensure!(!token.is_empty(), "cannot store an empty access token");
        let url = self
            .server_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .context("cannot store token without a server URL")?;
        let username = self
            .username
            .as_deref()
            .filter(|u| !u.is_empty())
            .context("cannot store token without a username")?;
        let cfg_dir = resolve_config_dir().context(
            "cannot determine config directory: neither XDG_CONFIG_HOME nor HOME is set",
        )?;
        let identity = token_keyring(url, Some(username));
        store_fallback_token(&cfg_dir, identity.clone(), token)?;
        if !skip_keyring {
            if let Ok(entry) = keyring::Entry::new(&identity, "access-token") {
                let _ = entry.set_password(token);
            }
        }
        let legacy = cfg_dir.join("token");
        if read_fallback_token(&legacy, &identity).is_some() {
            fs::remove_file(legacy).context("removing migrated token file")?;
        }
        Ok(())
    }

    /// Load the durable fallback first, then try the OS keyring, with seamless
    /// migration from the legacy `jellyfin-mpv` config/keyring identity.
    pub fn load_token(&self, skip_keyring: bool) -> Option<String> {
        self.load_token_with_origin(skip_keyring)
            .map(|(token, _)| token)
    }

    /// Same as [`Self::load_token`], additionally reporting whether the token
    /// was already stored in the current per-account fallback file or should be
    /// persisted to maintain the dual keyring + `0600` fallback invariant.
    pub fn load_token_with_origin(&self, skip_keyring: bool) -> Option<(String, TokenOrigin)> {
        let url = self.server_url.as_deref().unwrap_or_default();
        let expected_identity = token_keyring(url, self.username.as_deref());
        if let Some(cfg_dir) = resolve_config_dir() {
            if let Some(token) = read_fallback_token(
                &token_path_in(&cfg_dir, &expected_identity),
                &expected_identity,
            ) {
                return Some((token, TokenOrigin::CurrentFallback));
            }
            if let Some(token) = read_fallback_token(&cfg_dir.join("token"), &expected_identity) {
                return Some((token, TokenOrigin::NeedsPersist));
            }
        }
        if !skip_keyring {
            if let Ok(entry) = keyring::Entry::new(&expected_identity, "access-token") {
                if let Ok(token) = entry.get_password() {
                    return Some((token, TokenOrigin::NeedsPersist));
                }
            }
        }
        let legacy_identity = legacy_token_keyring(url, self.username.as_deref());
        let legacy_token = resolve_legacy_config_dir()
            .and_then(|legacy_dir| {
                read_fallback_token(
                    &token_path_in(&legacy_dir, &legacy_identity),
                    &legacy_identity,
                )
                .or_else(|| read_fallback_token(&legacy_dir.join("token"), &legacy_identity))
            })
            .or_else(|| {
                if skip_keyring {
                    return None;
                }
                keyring::Entry::new(&legacy_identity, "access-token")
                    .ok()
                    .and_then(|entry| entry.get_password().ok())
            });
        if let Some(token) = legacy_token {
            let origin = if self.store_token(&token, skip_keyring).is_ok() {
                TokenOrigin::CurrentFallback
            } else {
                TokenOrigin::NeedsPersist
            };
            return Some((token, origin));
        }
        None
    }

    pub fn clear_token(&self, skip_keyring: bool) {
        if let Err(err) = self.try_clear_token(skip_keyring) {
            eprintln!("failed to clear stored token: {err:#}");
        }
    }

    pub fn try_clear_token(&self, skip_keyring: bool) -> Result<()> {
        let url = self.server_url.as_deref().unwrap_or_default();
        let identity = token_keyring(url, self.username.as_deref());
        let legacy_identity = legacy_token_keyring(url, self.username.as_deref());
        let mut errors = Vec::new();
        if !skip_keyring {
            for key in [&identity, &legacy_identity] {
                match keyring::Entry::new(key, "access-token") {
                    Ok(entry) => match entry.delete_credential() {
                        Ok(()) | Err(keyring::Error::NoEntry) => {}
                        Err(err) => errors.push(format!("keyring: {err}")),
                    },
                    Err(err) => errors.push(format!("keyring entry: {err}")),
                }
            }
        }
        if let Some(cfg_dir) = resolve_config_dir() {
            let path = token_path_in(&cfg_dir, &identity);
            if let Err(err) = fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    errors.push(format!("removing {}: {err}", path.display()));
                }
            }
            let legacy = cfg_dir.join("token");
            if read_fallback_token(&legacy, &identity).is_some() {
                if let Err(err) = fs::remove_file(&legacy) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        errors.push(format!("removing {}: {err}", legacy.display()));
                    }
                }
            }
        }
        if let Some(legacy_dir) = resolve_legacy_config_dir() {
            let legacy_path = token_path_in(&legacy_dir, &legacy_identity);
            if let Err(err) = fs::remove_file(&legacy_path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    errors.push(format!("removing {}: {err}", legacy_path.display()));
                }
            }
            let legacy_single = legacy_dir.join("token");
            if read_fallback_token(&legacy_single, &legacy_identity).is_some() {
                if let Err(err) = fs::remove_file(&legacy_single) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        errors.push(format!("removing {}: {err}", legacy_single.display()));
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("{}", errors.join("; "))
        }
    }
}

#[cfg(test)]
pub(crate) fn install_test_keyring() -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    use std::collections::HashMap;
    use std::sync::{atomic::AtomicUsize, Arc};
    #[derive(Default, Debug)]
    struct Store(Mutex<HashMap<(String, String), Vec<u8>>>, Arc<AtomicUsize>);
    #[derive(Debug)]
    struct Cred((String, String), Arc<Store>);
    impl keyring::credential::CredentialApi for Cred {
        fn set_secret(&self, s: &[u8]) -> keyring::Result<()> {
            self.1 .1.fetch_add(1, Ordering::SeqCst);
            self.1 .0.lock().unwrap().insert(self.0.clone(), s.to_vec());
            Ok(())
        }
        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            self.1
                 .0
                .lock()
                .unwrap()
                .get(&self.0)
                .cloned()
                .ok_or(keyring::Error::NoEntry)
        }
        fn delete_credential(&self) -> keyring::Result<()> {
            self.1
                 .0
                .lock()
                .unwrap()
                .remove(&self.0)
                .map(|_| ())
                .ok_or(keyring::Error::NoEntry)
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn debug_fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Debug::fmt(self, f)
        }
    }
    struct Builder(Arc<Store>);
    impl keyring::credential::CredentialBuilderApi for Builder {
        fn build(
            &self,
            _: Option<&str>,
            s: &str,
            u: &str,
        ) -> keyring::Result<Box<keyring::Credential>> {
            Ok(Box::new(Cred((s.into(), u.into()), self.0.clone())))
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    let store = Arc::new(Store::default());
    let writes = store.1.clone();
    keyring::set_default_credential_builder(Box::new(Builder(store)));
    writes
}

#[cfg(all(test, unix))]
mod credential_contract_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    struct Sandbox(PathBuf);

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn isolated(case: &str) {
        let root = std::env::temp_dir().join(format!(
            "jellyfin-credential-test-{}-{}",
            std::process::id(),
            case
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let sandbox = Sandbox(root);
        if case == "restart" {
            run_child(&sandbox, "restart-write");
            run_child(&sandbox, "restart-read");
        } else {
            run_child(&sandbox, case);
        }
    }

    fn run_child(sandbox: &Sandbox, case: &str) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::credential_contract_tests::credential_child",
                "--nocapture",
            ])
            .env("JELLYFIN_CREDENTIAL_TEST_CASE", case)
            .env("XDG_CONFIG_HOME", &sandbox.0)
            .env("XDG_CACHE_HOME", &sandbox.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn fallback_roundtrip_permissions_and_clear() {
        isolated("roundtrip");
    }

    #[test]
    fn fallback_is_bound_to_server_and_account() {
        isolated("identity");
    }

    #[test]
    fn fallback_replacement_never_follows_existing_symlink() {
        isolated("symlink");
    }

    #[test]
    fn credentials_survive_process_restart_after_successful_volatile_keyring_save() {
        isolated("restart");
    }

    #[test]
    fn multiple_accounts_and_servers_keep_independent_credentials() {
        isolated("multiple");
    }

    #[test]
    fn legacy_account_and_token_migrate_without_losing_credentials() {
        isolated("legacy");
    }

    #[test]
    fn legacy_jellyfin_mpv_config_and_tokens_migrate_to_plenka() {
        isolated("legacy-app-name");
    }

    #[test]
    fn store_token_rejects_empty_server_or_username() {
        isolated("validate-token-inputs");
    }

    #[test]
    fn device_id_is_unique_and_persisted() {
        isolated("device-id");
    }

    #[test]
    fn corrupt_config_is_preserved_on_load() {
        isolated("corrupt-config");
    }

    #[test]
    fn atomic_config_save_never_follows_symlink() {
        isolated("config-symlink");
    }

    #[test]
    fn token_origin_distinguishes_current_fallback_from_keyring_and_legacy() {
        isolated("token-origin");
    }

    #[test]
    fn xdg_empty_vars_fall_back_to_home_and_unset_home_avoids_relative_paths() {
        let empty_xdg = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::credential_contract_tests::xdg_child",
                "--nocapture",
            ])
            .env("JELLYFIN_XDG_CASE", "empty-xdg")
            .env("XDG_CONFIG_HOME", "")
            .env("XDG_CACHE_HOME", "")
            .env("HOME", "/tmp/jellyfin-xdg-home-test")
            .output()
            .unwrap();
        assert!(
            empty_xdg.status.success(),
            "{}",
            String::from_utf8_lossy(&empty_xdg.stderr)
        );

        let unset_both = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::credential_contract_tests::xdg_child",
                "--nocapture",
            ])
            .env("JELLYFIN_XDG_CASE", "unset-both")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("HOME")
            .output()
            .unwrap();
        assert!(
            unset_both.status.success(),
            "{}",
            String::from_utf8_lossy(&unset_both.stderr)
        );
    }

    #[test]
    fn xdg_child() {
        let Ok(case) = std::env::var("JELLYFIN_XDG_CASE") else {
            return;
        };
        match case.as_str() {
            "empty-xdg" => {
                assert_eq!(
                    config_dir(),
                    PathBuf::from("/tmp/jellyfin-xdg-home-test/.config/plenka")
                );
                assert_eq!(
                    cache_dir(),
                    PathBuf::from("/tmp/jellyfin-xdg-home-test/.cache/plenka")
                );
            }
            "unset-both" => {
                assert!(config_dir().is_absolute());
                assert!(cache_dir().is_absolute());
                assert_ne!(config_dir(), PathBuf::from(".config/plenka"));
                assert_ne!(cache_dir(), PathBuf::from(".cache/plenka"));
                assert!(StoredConfig::default().save().is_err());
            }
            _ => panic!("unknown xdg test case"),
        }
    }

    #[test]
    fn credential_child() {
        let Ok(case) = std::env::var("JELLYFIN_CREDENTIAL_TEST_CASE") else {
            return;
        };
        let config = StoredConfig {
            server_url: Some("https://server-a.test".into()),
            username: Some("alice".into()),
            user_id: Some("alice-id".into()),
            ..Default::default()
        };
        let path = token_path_in(
            &config_dir(),
            &token_keyring(
                config.server_url.as_deref().unwrap(),
                config.username.as_deref(),
            ),
        );
        match case.as_str() {
            "multiple" => {
                let mut bob = config.clone();
                bob.username = Some("bob".into());
                bob.user_id = Some("bob-id".into());
                let mut elsewhere = config.clone();
                elsewhere.server_url = Some("https://server-b.test".into());
                config.store_token("alice-token", true).unwrap();
                bob.store_token("bob-token", true).unwrap();
                elsewhere.store_token("other-server-token", true).unwrap();
                assert_eq!(config.load_token(true).as_deref(), Some("alice-token"));
                assert_eq!(bob.load_token(true).as_deref(), Some("bob-token"));
                assert_eq!(
                    elsewhere.load_token(true).as_deref(),
                    Some("other-server-token")
                );
                bob.clear_token(true);
                assert!(bob.load_token(true).is_none());
                assert_eq!(config.load_token(true).as_deref(), Some("alice-token"));
                assert_eq!(
                    elsewhere.load_token(true).as_deref(),
                    Some("other-server-token")
                );
            }
            "legacy" => {
                config.save().unwrap();
                let legacy = config_dir().join("token");
                fs::write(
                    &legacy,
                    serde_json::to_vec(&FallbackToken {
                        identity: token_keyring(
                            config.server_url.as_deref().unwrap(),
                            config.username.as_deref(),
                        ),
                        token: "legacy-token".into(),
                    })
                    .unwrap(),
                )
                .unwrap();
                let restored = StoredConfig::load();
                assert_eq!(restored.servers.len(), 1);
                assert_eq!(restored.servers[0].accounts[0].username, "alice");
                assert_eq!(restored.load_token(true).as_deref(), Some("legacy-token"));
                let mut other = config.clone();
                other.username = Some("bob".into());
                other.store_token("bob-token", true).unwrap();
                other.clear_token(true);
                assert_eq!(restored.load_token(true).as_deref(), Some("legacy-token"));
                restored.store_token("legacy-token", true).unwrap();
                assert!(!legacy.exists());
                assert_eq!(restored.load_token(true).as_deref(), Some("legacy-token"));
                restored.save().unwrap();
                assert_eq!(StoredConfig::load().servers, restored.servers);
            }
            "legacy-app-name" => {
                let legacy_dir = resolve_legacy_config_dir().unwrap();
                fs::create_dir_all(&legacy_dir).unwrap();
                let mut old_cfg = config.clone();
                old_cfg.immersive_ui = true;
                fs::write(
                    legacy_dir.join("config.json"),
                    serde_json::to_vec(&old_cfg).unwrap(),
                )
                .unwrap();
                let old_id = legacy_token_keyring(
                    old_cfg.server_url.as_deref().unwrap(),
                    old_cfg.username.as_deref(),
                );
                store_fallback_token(&legacy_dir, old_id, "migrated-token").unwrap();

                let restored = StoredConfig::load();
                assert!(restored.immersive_ui);
                assert_eq!(restored.server_url, old_cfg.server_url);
                assert!(config_path().exists());
                assert_eq!(restored.load_token(true).as_deref(), Some("migrated-token"));
                assert!(path.exists(), "migrated token should persist under plenka");
                restored.try_clear_token(true).unwrap();
                assert!(
                    restored.load_token(true).is_none(),
                    "clearing token must also remove legacy token"
                );
            }
            "restart-write" => {
                // A successful in-memory keyring write must retain the disk
                // fallback: the Linux native keyring does not survive reboot.
                keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
                config.store_token("fixture-token", false).unwrap();
                config.save().unwrap();
            }
            "restart-read" => {
                keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
                let restored = StoredConfig::load();
                assert_eq!(restored.server_url, config.server_url);
                assert_eq!(restored.username, config.username);
                assert_eq!(restored.user_id, config.user_id);
                assert_eq!(restored.load_token(false).as_deref(), Some("fixture-token"));
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(
                    fs::metadata(path.parent().unwrap())
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
            }
            "roundtrip" => {
                config.store_token("fixture-token", true).unwrap();
                let fresh = config.clone();
                assert_eq!(fresh.load_token(true).as_deref(), Some("fixture-token"));
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(
                    fs::metadata(path.parent().unwrap())
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
                config.store_token("replacement-token", true).unwrap();
                assert_eq!(fresh.load_token(true).as_deref(), Some("replacement-token"));
                config.try_clear_token(true).unwrap();
                assert!(fresh.load_token(true).is_none());
            }
            "identity" => {
                config.store_token("alice-token", true).unwrap();
                let mut other = config.clone();
                other.username = Some("bob".into());
                other.user_id = Some("bob-id".into());
                assert!(
                    other.load_token(true).is_none(),
                    "another account received Alice's token"
                );
                other = config.clone();
                other.server_url = Some("https://server-b.test".into());
                assert!(
                    other.load_token(true).is_none(),
                    "another server received Alice's token"
                );
            }
            "symlink" => {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let victim = config_dir().join("unrelated-file");
                fs::write(&victim, "preserve me").unwrap();
                fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
                symlink(
                    &victim,
                    path.parent()
                        .unwrap()
                        .join(format!("token.{}.0.tmp", std::process::id())),
                )
                .unwrap();
                config.store_token("fixture-token", true).unwrap();
                assert_eq!(config.load_token(true).as_deref(), Some("fixture-token"));
                assert_eq!(fs::read_to_string(&victim).unwrap(), "preserve me");
                assert_eq!(
                    fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
                    0o644
                );
            }
            "validate-token-inputs" => {
                let mut missing_url = config.clone();
                missing_url.server_url = None;
                assert!(missing_url.store_token("tok", true).is_err());
                missing_url.server_url = Some("   ".into());
                assert!(missing_url.store_token("tok", true).is_err());

                let mut missing_user = config.clone();
                missing_user.username = None;
                assert!(missing_user.store_token("tok", true).is_err());
                missing_user.username = Some(String::new());
                assert!(missing_user.store_token("tok", true).is_err());
            }
            "device-id" => {
                let first = StoredConfig::load();
                let id1 = first.device_id();
                assert!(id1.starts_with("plenka-"));
                assert_ne!(id1, "plenka-");
                let second = StoredConfig::load();
                assert_eq!(second.device_id(), id1);

                // Existing persisted device_id must stay untouched.
                let mut custom = second.clone();
                custom.device_id = Some("custom-device-42".into());
                custom.save().unwrap();
                assert_eq!(StoredConfig::load().device_id(), "custom-device-42");

                // Unlinking config generates a different unique ID.
                fs::remove_file(config_path()).unwrap();
                let third = StoredConfig::load();
                assert_ne!(third.device_id(), id1);
                assert_ne!(third.device_id(), "custom-device-42");
            }
            "corrupt-config" => {
                fs::create_dir_all(config_dir()).unwrap();
                fs::write(config_path(), "{corrupt json!!!").unwrap();
                let loaded = StoredConfig::load();
                assert!(loaded.servers.is_empty());
                assert_eq!(
                    fs::read_to_string(config_path()).unwrap(),
                    "{corrupt json!!!"
                );
            }
            "config-symlink" => {
                fs::create_dir_all(config_dir()).unwrap();
                let victim = config_dir().join("victim");
                fs::write(&victim, "keep").unwrap();
                symlink(
                    &victim,
                    config_dir().join(format!("config.{}.0.tmp", std::process::id())),
                )
                .unwrap();
                config.save().unwrap();
                assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
                assert_eq!(StoredConfig::load().server_url, config.server_url);
            }
            "token-origin" => {
                let writes = install_test_keyring();
                let cfg_dir = config_dir();
                let identity = token_keyring("https://server-a.test", Some("alice"));
                config.store_token("tok-1", false).unwrap();
                assert_eq!(writes.load(Ordering::SeqCst), 1);
                assert_eq!(
                    config.load_token_with_origin(false),
                    Some(("tok-1".into(), TokenOrigin::CurrentFallback))
                );
                fs::remove_file(token_path_in(&cfg_dir, &identity)).unwrap();
                assert_eq!(
                    config.load_token_with_origin(false),
                    Some(("tok-1".into(), TokenOrigin::NeedsPersist))
                );
                config.clear_token(false);
                fs::create_dir_all(&cfg_dir).unwrap();
                let legacy = FallbackToken {
                    identity,
                    token: "tok-legacy".into(),
                };
                fs::write(cfg_dir.join("token"), serde_json::to_vec(&legacy).unwrap()).unwrap();
                assert_eq!(
                    config.load_token_with_origin(true),
                    Some(("tok-legacy".into(), TokenOrigin::NeedsPersist))
                );
            }
            _ => panic!("unknown credential test case"),
        }
    }
}

#[cfg(test)]
mod cache_contract_tests {
    use super::{cache_key, enforce_cache_limit_in, StoredConfig};
    use std::fs;
    use std::time::{Duration, SystemTime};

    #[test]
    fn cache_keys_are_scoped_by_server_and_account() {
        let item = ["item-a", "Primary", "tag-a"];
        let server_a = cache_key(&["https://server-a", "alice", item[0], item[1], item[2]]);
        let server_b = cache_key(&["https://server-b", "alice", item[0], item[1], item[2]]);
        let account_b = cache_key(&["https://server-a", "bob", item[0], item[1], item[2]]);
        assert_ne!(server_a, server_b);
        assert_ne!(server_a, account_b);
    }

    #[test]
    fn library_preferences_round_trip() {
        let config = StoredConfig {
            library_order: vec!["shows".into(), "movies".into()],
            hidden_libraries: vec!["music".into()],
            home_section_order: vec!["next-up".into(), "continue-watching".into()],
            hidden_home_sections: vec!["latest:movies".into()],
            play_whole_series: true,
            ..StoredConfig::default()
        };
        let encoded = serde_json::to_string(&config).unwrap();
        let decoded: StoredConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.library_order, config.library_order);
        assert_eq!(decoded.hidden_libraries, config.hidden_libraries);
        assert_eq!(decoded.home_section_order, config.home_section_order);
        assert_eq!(decoded.hidden_home_sections, config.hidden_home_sections);
        assert!(decoded.play_whole_series);
        assert!(!decoded.immersive_ui);

        let immersive = StoredConfig {
            immersive_ui: true,
            ..StoredConfig::default()
        };
        let encoded_immersive = serde_json::to_string(&immersive).unwrap();
        let decoded_immersive: StoredConfig = serde_json::from_str(&encoded_immersive).unwrap();
        assert!(decoded_immersive.immersive_ui);
    }

    #[test]
    fn enforce_cache_limit_evicts_oldest_files_when_over_budget() {
        let root =
            std::env::temp_dir().join(format!("jellyfin-cache-evict-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sub = root.join("images");
        fs::create_dir_all(&sub).unwrap();

        let old_file = sub.join("old.img");
        let new_file = sub.join("new.img");
        let one_mb = vec![b'x'; 1024 * 1024];
        fs::write(&old_file, &one_mb).unwrap();
        fs::write(&new_file, &one_mb).unwrap();

        let old_time = SystemTime::now() - Duration::from_secs(600);
        let old_handle = fs::OpenOptions::new().write(true).open(&old_file).unwrap();
        old_handle.set_modified(old_time).unwrap();

        // Budget is 1 MiB, total is 2 MiB -> oldest file evicted, newest retained.
        enforce_cache_limit_in(&root, 1);
        assert!(!old_file.exists());
        assert!(new_file.exists());

        // Zero budget evicts remaining files.
        enforce_cache_limit_in(&root, 0);
        assert!(!new_file.exists());

        let _ = fs::remove_dir_all(&root);
    }
}
