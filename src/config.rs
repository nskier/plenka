use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "jellyfin-mpv";
pub const CLIENT_NAME: &str = "jellyfin-mpv";
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEVICE_NAME: &str = "Local machine";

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

#[derive(Clone, Debug, Serialize, Deserialize)]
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
        }
    }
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
        // Fall back to a host-based id; persisted on next save.
        let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "jellyfin-mpv".into());
        let mut digest = [0u8; 8];
        let mut acc: u64 = 0xcbf29ce484222325;
        for b in host.bytes() {
            acc ^= b as u64;
            acc = acc.wrapping_mul(0x100000001b3);
        }
        digest.copy_from_slice(&acc.to_be_bytes());
        format!("jellyfin-mpv-{}", hex_str(&digest))
    }
}

fn hex_str(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").unwrap_or_default();
            PathBuf::from(home).join(".config")
        });
    base.join(APP_NAME)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").unwrap_or_default();
            PathBuf::from(home).join(".cache")
        });
    base.join(APP_NAME)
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

pub fn enforce_cache_limit(limit_mb: u32) {
    let limit = u64::from(limit_mb) * 1024 * 1024;
    let mut files = Vec::new();
    collect_cache_files(&cache_dir(), &mut files);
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

fn collect_cache_files(
    dir: &std::path::Path,
    files: &mut Vec<(PathBuf, u64, std::time::SystemTime)>,
) {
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
        } else if metadata.is_file() {
            files.push((
                path,
                metadata.len(),
                metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            ));
        }
    }
}

pub fn invalidate_series_cache() {
    let _ = std::fs::remove_dir_all(cache_dir().join("series"));
}

/// The keyring service/username used to store the access token.
fn token_keyring(server_url: &str, username: Option<&str>) -> String {
    format!(
        "jellyfin-mpv:{}@{}",
        username.unwrap_or_default(),
        server_url.trim_end_matches('/')
    )
}

#[derive(Debug, Serialize, Deserialize)]
struct FallbackToken {
    identity: String,
    token: String,
}

static NEXT_TOKEN_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn token_path(identity: &str) -> PathBuf {
    config_dir()
        .join("tokens")
        .join(format!("{}.json", cache_key(&[identity])))
}

fn read_fallback_token(path: &std::path::Path, identity: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let fallback: FallbackToken = serde_json::from_str(&text).ok()?;
    (fallback.identity == identity && !fallback.token.is_empty()).then_some(fallback.token)
}

fn store_fallback_token(identity: String, token: &str) -> Result<()> {
    let destination = token_path(&identity);
    let dir = destination.parent().context("missing token directory")?;
    fs::create_dir_all(&dir).context("creating config dir")?;
    loop {
        let id = NEXT_TOKEN_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("token.{}.{id}.tmp", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                let result = (|| {
                    let contents = serde_json::to_vec(&FallbackToken {
                        identity,
                        token: token.to_string(),
                    })
                    .context("serializing fallback token")?;
                    file.write_all(&contents).context("writing token file")?;
                    file.sync_all().context("syncing token file")?;
                    fs::rename(&path, &destination).context("installing token file")?;
                    Ok::<(), anyhow::Error>(())
                })();
                if result.is_err() {
                    let _ = fs::remove_file(&path);
                }
                return result;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("opening token file"),
        }
    }
}

impl StoredConfig {
    pub fn load() -> Self {
        let path = config_path();
        match fs::read_to_string(&path) {
            Ok(text) => {
                let mut config: Self = serde_json::from_str(&text).unwrap_or_default();
                config.migrate_account();
                config
            }
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = config_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating config dir {}", dir.display()))?;
        fs::write(
            config_path(),
            serde_json::to_string_pretty(self).context("serializing config")?,
        )
        .with_context(|| "writing config file")?;
        Ok(())
    }

    /// Store the token in both the OS keyring and a 0600 fallback file.
    pub fn store_token(&self, token: &str, skip_keyring: bool) -> Result<()> {
        anyhow::ensure!(!token.is_empty(), "cannot store an empty access token");
        let url = self.server_url.as_deref().unwrap_or_default();
        let identity = token_keyring(url, self.username.as_deref());
        store_fallback_token(identity.clone(), token)?;
        if !skip_keyring {
            if let Ok(entry) = keyring::Entry::new(
                &token_keyring(url, self.username.as_deref()),
                "access-token",
            ) {
                let _ = entry.set_password(token);
            }
        }
        let legacy = config_dir().join("token");
        if read_fallback_token(&legacy, &identity).is_some() {
            fs::remove_file(legacy).context("removing migrated token file")?;
        }
        Ok(())
    }

    /// Load the durable fallback first, then try the OS keyring.
    pub fn load_token(&self, skip_keyring: bool) -> Option<String> {
        let url = self.server_url.as_deref().unwrap_or_default();
        let expected_identity = token_keyring(url, self.username.as_deref());
        if let Some(token) =
            read_fallback_token(&token_path(&expected_identity), &expected_identity)
                .or_else(|| read_fallback_token(&config_dir().join("token"), &expected_identity))
        {
            return Some(token);
        }
        if !skip_keyring {
            if let Ok(entry) = keyring::Entry::new(&expected_identity, "access-token") {
                if let Ok(token) = entry.get_password() {
                    return Some(token);
                }
            }
        }
        None
    }

    pub fn clear_token(&self, skip_keyring: bool) {
        let url = self.server_url.as_deref().unwrap_or_default();
        if !skip_keyring {
            if let Ok(entry) = keyring::Entry::new(
                &token_keyring(url, self.username.as_deref()),
                "access-token",
            ) {
                let _ = entry.delete_credential();
            }
        }
        let identity = token_keyring(url, self.username.as_deref());
        let _ = fs::remove_file(token_path(&identity));
        let legacy = config_dir().join("token");
        if read_fallback_token(&legacy, &identity).is_some() {
            let _ = fs::remove_file(legacy);
        }
    }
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
        let path = token_path(&token_keyring(
            config.server_url.as_deref().unwrap(),
            config.username.as_deref(),
        ));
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
            }
            "roundtrip" => {
                config.store_token("fixture-token", true).unwrap();
                let fresh = config.clone();
                assert_eq!(fresh.load_token(true).as_deref(), Some("fixture-token"));
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                config.store_token("replacement-token", true).unwrap();
                assert_eq!(fresh.load_token(true).as_deref(), Some("replacement-token"));
                config.clear_token(true);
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
            _ => panic!("unknown credential test case"),
        }
    }
}

#[cfg(test)]
mod cache_contract_tests {
    use super::{cache_key, StoredConfig};

    #[test]
    fn cache_keys_are_scoped_by_server_and_account() {
        let item = ["item-a", "Primary", "tag-a"];
        let server_a = cache_key(&["https://server-a", "alice", &item[0], item[1], item[2]]);
        let server_b = cache_key(&["https://server-b", "alice", &item[0], item[1], item[2]]);
        let account_b = cache_key(&["https://server-a", "bob", &item[0], item[1], item[2]]);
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
    }
}
