use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use serde_json::json;
use tokio::sync::{mpsc, watch};

pub mod discovery;
pub mod models;
#[cfg(test)]
pub(crate) mod session_contract_tests;
mod websocket;

use self::models::*;
use crate::config::{CLIENT_NAME, CLIENT_VERSION, DEVICE_NAME};

pub const FIELD_INFO: &str = "Overview,ParentId,PrimaryImageAspectRatio";
pub const FIELD_DETAIL: &str = "MediaSources,MediaStreams,Overview,Chapters,Trickplay,Studios,Genres,ParentId,PrimaryImageAspectRatio,DateLastSaved,Etag,RecursiveItemCount";
pub const FIELD_PLAYBACK: &str = "MediaSources,MediaStreams,Trickplay,SeriesId,SeasonId,SeriesName,IndexNumber,ParentIndexNumber";
pub const FIELD_LIBRARY_SYNC: &str = "DateLastSaved,Etag,SortName,OriginalTitle,Overview,Genres,Studios,OfficialRating,CommunityRating,ProductionYear,PremiereDate,RunTimeTicks,Container,DateCreated,ParentId,SeriesId,SeasonId,SeriesName,SeasonName,ParentIndexNumber,IndexNumber,PrimaryImageAspectRatio,ImageTags,BackdropImageTags,ParentBackdropItemId,ParentBackdropImageTags,ParentLogoItemId,ParentLogoImageTag,ChildCount,RecursiveItemCount";
pub const FIELD_SEASON: &str = "ChildCount,RecursiveItemCount,ParentId,PrimaryImageAspectRatio";
pub const FIELD_EPISODE: &str = "Overview,ParentId,PrimaryImageAspectRatio";
pub const MAX_DIRECT_PLAY_BITRATE: i32 = 1_000_000_000;

const IMAGE_TYPES_LIST: &str = "Primary,Thumb";
const IMAGE_TYPES_HOME: &str = "Primary,Thumb,Backdrop,Logo";

const SUBTITLE_EMBED_AND_EXTERNAL: &str = "srt subrip ass ssa vtt webvtt sub idx vobsub smi sami tx3g mov_text pgs pgssub dvdsub dvbsub dvb_teletext xsub ttml lrc microdvd mpl2 jacosub realtext vplayer";
const SUBTITLE_EMBED_ONLY: &str = "eia_608 eia_708";

fn hls_profile(container: &str, video: &str, audio: &str) -> serde_json::Value {
    json!({
        "Type": "Video", "Container": container, "Protocol": "hls",
        "VideoCodec": video, "AudioCodec": audio, "Context": "Streaming",
        "EnableMpegtsM2TsMode": false, "TranscodeSeekInfo": "Auto",
        "CopyTimestamps": false, "EnableSubtitlesInManifest": false,
        "MinSegments": 1, "SegmentLength": 0, "BreakOnNonKeyFrames": false
    })
}

pub fn device_profile() -> serde_json::Value {
    let mut subs: Vec<serde_json::Value> = SUBTITLE_EMBED_AND_EXTERNAL
        .split_whitespace()
        .flat_map(|f| {
            [
                json!({"Format": f, "Method": "Embed"}),
                json!({"Format": f, "Method": "External"}),
            ]
        })
        .collect();
    subs.extend(
        SUBTITLE_EMBED_ONLY
            .split_whitespace()
            .map(|f| json!({"Format": f, "Method": "Embed"})),
    );
    json!({
        "MaxStreamingBitrate": MAX_DIRECT_PLAY_BITRATE,
        "MaxStaticBitrate": MAX_DIRECT_PLAY_BITRATE,
        "MusicStreamingTranscodingBitrate": 192000,
        "DirectPlayProfiles": [{"Type": "Video"}],
        "TranscodingProfiles": [
            hls_profile("mp4", "hevc,av1,h264", "aac,opus,ac3,eac3,flac"),
            hls_profile("ts", "hevc,h264", "aac,ac3,eac3,mp3")
        ],
        "ContainerProfiles": [],
        "CodecProfiles": [],
        "ResponseProfiles": [],
        "SubtitleProfiles": subs
    })
}

/// Query options for listing items under the active user's library.
#[derive(Clone, Debug, Default)]
pub struct ItemsQuery<'a> {
    pub ids: Option<&'a str>,
    pub parent_id: Option<&'a str>,
    pub item_types: &'a [&'a str],
    pub recursive: bool,
    pub sort_by: Option<&'a str>,
    pub sort_order: Option<&'a str>,
    pub filters: Option<&'a str>,
    pub search_term: Option<&'a str>,
    pub min_date_last_saved: Option<&'a str>,
    pub fields: Option<&'a str>,
    pub start_index: Option<u32>,
    pub limit: Option<u32>,
    pub enable_total_record_count: Option<bool>,
}

impl<'a> ItemsQuery<'a> {
    pub fn new() -> Self {
        Self::default()
    }
}

/// A snapshot of the connection settings, safe to send across threads.
#[derive(Clone, Debug)]
pub struct Session {
    pub base_url: String,
    pub token: Option<String>,
    pub user_id: Option<String>,
    pub server_id: Option<String>,
    pub server_name: Option<String>,
    pub device_id: String,
}

impl Session {
    pub fn authenticated(
        mut self,
        result: AuthenticationResult,
        username: Option<&str>,
    ) -> Result<(Self, String)> {
        let token = result
            .access_token
            .filter(|token| !token.is_empty())
            .context("server did not return an access token")?;
        let user = result.user.context("server did not return a user")?;
        let user_id = user
            .id
            .filter(|id| !id.is_empty())
            .context("server did not return a user ID")?;
        let username = user
            .name
            .filter(|name| !name.is_empty())
            .or_else(|| username.map(str::to_string))
            .context("server did not return a username")?;
        self.token = Some(token);
        self.user_id = Some(user_id);
        self.server_id = result.server_id.or(self.server_id);
        Ok((self, username))
    }

    pub fn is_authenticated(&self) -> bool {
        self.user_id.as_deref().is_some_and(|id| !id.is_empty())
            && self.token.as_deref().is_some_and(|token| !token.is_empty())
    }

    pub fn auth_header_value(&self) -> String {
        let token = sanitize_header_param(self.token.as_deref().unwrap_or(""));
        let device_id = sanitize_header_param(&self.device_id);
        format!(
            "MediaBrowser Client=\"{}\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\", Token=\"{}\"",
            CLIENT_NAME, DEVICE_NAME, device_id, CLIENT_VERSION, token
        )
    }

    /// Absolute URL for an API path (path expected to start with `/`).
    pub fn url(&self, path: &str) -> String {
        let base = self.base_url.trim_end_matches('/');
        if path.is_empty() || path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    }
}

/// The raw client state, protected by a mutex.
#[derive(Clone)]
pub struct Client {
    pub session: Session,
    http: Arc<tokio::sync::OnceCell<reqwest::Client>>,
    generation: u64,
}

impl Client {
    pub fn new(base_url: &str, device_id: String) -> Self {
        Client {
            session: Session {
                base_url: base_url.to_string(),
                token: None,
                user_id: None,
                server_id: None,
                server_name: None,
                device_id,
            },
            http: Arc::new(tokio::sync::OnceCell::new()),
            generation: 0,
        }
    }
}

static SHARED_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();

/// Process-wide TLS configuration backed by `aws-lc-rs` and the OS trust store
/// (`rustls-platform-verifier`), shared by HTTP (`reqwest`) and WebSocket
/// (`tokio-tungstenite`) so LAN/self-signed OS-trusted CAs work consistently
/// and the system certificate bundle is parsed only once.
pub(crate) fn shared_tls_config() -> &'static Arc<rustls::ClientConfig> {
    SHARED_TLS_CONFIG.get_or_init(|| {
        let provider = rustls::crypto::CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
        let verifier = rustls_platform_verifier::Verifier::new(provider.clone())
            .expect("initializing OS TLS certificate verifier");
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("configuring TLS protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        // WebSocket upgrades require HTTP/1.1; HTTP clients clone this config
        // (sharing the Arc<Verifier> and session cache) and advertise h2 + http/1.1.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(config)
    })
}

pub(crate) async fn shared_tls_config_async() -> Arc<rustls::ClientConfig> {
    if let Some(config) = SHARED_TLS_CONFIG.get() {
        return Arc::clone(config);
    }
    tokio::task::spawn_blocking(|| Arc::clone(shared_tls_config()))
        .await
        .expect("initializing shared TLS config")
}

fn http_tls_config() -> rustls::ClientConfig {
    let mut config = (**shared_tls_config()).clone();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config
}

const NSS_CACHE_TTL: Duration = Duration::from_secs(60);
const HICKORY_TIMEOUT: Duration = Duration::from_secs(2);

type NssCache = Mutex<HashMap<String, (Instant, Vec<SocketAddr>)>>;

#[derive(Clone)]
struct CachedDnsResolver {
    hickory: Arc<OnceLock<Option<hickory_resolver::TokioResolver>>>,
    nss_cache: Arc<NssCache>,
    hickory_timeout: Duration,
}

impl Default for CachedDnsResolver {
    fn default() -> Self {
        Self {
            hickory: Arc::new(OnceLock::new()),
            nss_cache: Arc::new(Mutex::new(HashMap::new())),
            hickory_timeout: HICKORY_TIMEOUT,
        }
    }
}

fn is_local_mdns(host: &str) -> bool {
    host.trim_end_matches('.')
        .to_ascii_lowercase()
        .strip_suffix(".local")
        .is_some_and(|prefix| !prefix.is_empty())
}

impl CachedDnsResolver {
    async fn resolve_with<F, Fut>(
        &self,
        host: &str,
        nss_lookup: F,
    ) -> Result<reqwest::dns::Addrs, Box<dyn std::error::Error + Send + Sync>>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = std::io::Result<Vec<SocketAddr>>>,
    {
        let key = host.trim_end_matches('.').to_ascii_lowercase();
        if let Some((expires, addrs)) = self.nss_cache.lock().unwrap().get(&key) {
            if Instant::now() < *expires {
                return Ok(Box::new(addrs.clone().into_iter()));
            }
        }
        if !is_local_mdns(&key) {
            let resolver = self.hickory.get_or_init(|| {
                let mut builder = hickory_resolver::TokioResolver::builder_tokio().ok()?;
                builder.options_mut().ip_strategy =
                    hickory_resolver::config::LookupIpStrategy::Ipv6AndIpv4;
                builder.build().ok()
            });
            if let Some(resolver) = resolver {
                if let Ok(Ok(lookup)) =
                    tokio::time::timeout(self.hickory_timeout, resolver.lookup_ip(host)).await
                {
                    let addrs: Vec<_> = lookup.iter().map(|ip| SocketAddr::new(ip, 0)).collect();
                    if !addrs.is_empty() {
                        return Ok(Box::new(addrs.into_iter()));
                    }
                }
            }
        }
        let addrs = nss_lookup(host.to_string()).await?;
        if !addrs.is_empty() {
            let mut cache = self.nss_cache.lock().unwrap();
            if cache.len() >= 64 {
                let now = Instant::now();
                cache.retain(|_, (exp, _)| now < *exp);
                if cache.len() >= 64 {
                    cache.clear();
                }
            }
            cache.insert(key, (Instant::now() + NSS_CACHE_TTL, addrs.clone()));
        }
        Ok(Box::new(addrs.into_iter()))
    }
}

impl reqwest::dns::Resolve for CachedDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let resolver = self.clone();
        Box::pin(async move {
            resolver
                .resolve_with(name.as_str(), |host| async move {
                    Ok(tokio::net::lookup_host((host.as_str(), 0)).await?.collect())
                })
                .await
        })
    }
}

fn build_http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
        // Explicit 2 MiB stream / 8 MiB connection H2 windows; omit
        // `http2_adaptive_window(true)`, which hyper overrides back to 64 KiB.
        .http2_initial_stream_window_size(Some(2 * 1024 * 1024))
        .http2_initial_connection_window_size(Some(8 * 1024 * 1024))
        .http2_keep_alive_interval(Some(Duration::from_secs(30)))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .dns_resolver(Arc::new(CachedDnsResolver::default()))
        .tls_backend_preconfigured(http_tls_config())
        .build()
        .expect("building http client")
}

/// The shareable API handle used from async tasks.
#[derive(Clone)]
pub struct Api {
    inner: Arc<Mutex<Client>>,
    http: Arc<tokio::sync::OnceCell<reqwest::Client>>,
    /// Sender for events bubbling up to the UI main loop.
    events: mpsc::UnboundedSender<ApiEvent>,
    generation_tx: watch::Sender<u64>,
}

#[derive(Debug, Clone)]
pub enum ApiEvent {
    AuthFailed(u64),
    ContentChanged {
        generation: u64,
        item_ids: Vec<String>,
    },
    UserDataChanged {
        generation: u64,
        items: Vec<UserDataChangeItem>,
    },
    LibraryChanged {
        generation: u64,
        delta: LibraryChangeDelta,
    },
    LocalUserDataChanged {
        generation: u64,
        item_id: String,
        user_data: UserDataDto,
    },
    LocalContentChanged(u64),
    WebSocketConnected,
}

impl Api {
    pub fn new(client: Client) -> (Api, mpsc::UnboundedReceiver<ApiEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (generation_tx, _) = watch::channel(client.generation);
        let http = client.http.clone();
        (
            Api {
                inner: Arc::new(Mutex::new(client)),
                http,
                events: tx,
                generation_tx,
            },
            rx,
        )
    }

    pub fn snapshot(&self) -> Session {
        self.inner.lock().unwrap().session.clone()
    }

    pub fn snapshot_with_generation(&self) -> (Session, u64) {
        let client = self.inner.lock().unwrap();
        (client.session.clone(), client.generation)
    }

    pub fn set_session(&self, session: Session) {
        let mut c = self.inner.lock().unwrap();
        c.session = session;
        c.generation = c.generation.wrapping_add(1);
        let _ = self.generation_tx.send(c.generation);
    }

    pub fn generation(&self) -> u64 {
        self.snapshot_with_generation().1
    }

    pub fn emit_content_changed_if_current(&self, generation: u64) {
        self.emit_content_changed_for_items_if_current(generation, Vec::new());
    }

    pub fn emit_content_changed_for_items_if_current(
        &self,
        generation: u64,
        item_ids: Vec<String>,
    ) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self.events.send(ApiEvent::ContentChanged {
                generation,
                item_ids,
            });
        }
    }

    pub fn emit_user_data_changed_if_current(
        &self,
        generation: u64,
        items: Vec<UserDataChangeItem>,
    ) {
        if self.snapshot_with_generation().1 == generation && !items.is_empty() {
            let _ = self
                .events
                .send(ApiEvent::UserDataChanged { generation, items });
        }
    }

    pub fn emit_library_changed_if_current(&self, generation: u64, delta: LibraryChangeDelta) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self
                .events
                .send(ApiEvent::LibraryChanged { generation, delta });
        }
    }

    pub fn emit_local_user_data_changed_if_current(
        &self,
        generation: u64,
        item_id: String,
        user_data: UserDataDto,
    ) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self.events.send(ApiEvent::LocalUserDataChanged {
                generation,
                item_id,
                user_data,
            });
        }
    }

    pub fn emit_local_content_changed(&self) {
        let _ = self
            .events
            .send(ApiEvent::LocalContentChanged(self.generation()));
    }

    pub fn is_authenticated(&self) -> bool {
        self.snapshot().is_authenticated()
    }

    pub(crate) fn subscribe_generation(&self) -> watch::Receiver<u64> {
        self.generation_tx.subscribe()
    }

    pub(crate) fn events_is_closed(&self) -> bool {
        self.events.is_closed()
    }

    pub(crate) async fn events_closed(&self) {
        self.events.closed().await;
    }

    pub(crate) fn emit_auth_failed_if_current(&self, generation: u64) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self.events.send(ApiEvent::AuthFailed(generation));
        }
    }

    pub(crate) fn emit_websocket_connected_if_current(&self, generation: u64) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self.events.send(ApiEvent::WebSocketConnected);
        }
    }

    /// Warm the underlying HTTP client (including OS CA trust loading) on
    /// Tokio's blocking pool so it can overlap with UI construction.
    pub async fn warm_http_client(&self) {
        let _ = self.http().await;
    }

    async fn http(&self) -> reqwest::Client {
        self.http
            .get_or_init(|| async {
                tokio::task::spawn_blocking(|| build_http_client(Duration::from_secs(30)))
                    .await
                    .expect("building http client")
            })
            .await
            .clone()
    }

    async fn send_authed_url(
        &self,
        session: &Session,
        generation: Option<u64>,
        method: Method,
        url: String,
        build: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
        context_msg: &str,
    ) -> Result<reqwest::Response> {
        let auth = HeaderValue::from_str(&session.auth_header_value())
            .context("building Jellyfin authorization header")?;
        let req = self
            .http()
            .await
            .request(method, url)
            .header(AUTHORIZATION, auth);
        let res = build(req)
            .send()
            .await
            .with_context(|| context_msg.to_string())?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            if let Some(gen) = generation {
                self.emit_auth_failed_if_current(gen);
            }
        }
        res.error_for_status()
            .with_context(|| context_msg.to_string())
    }

    async fn send_authed(
        &self,
        session: &Session,
        generation: Option<u64>,
        method: Method,
        path: &str,
        build: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
        context_msg: &str,
    ) -> Result<reqwest::Response> {
        self.send_authed_url(
            session,
            generation,
            method,
            session.url(path),
            build,
            context_msg,
        )
        .await
    }

    // -- Authentication -------------------------------------------------

    pub async fn authenticate_with(
        &self,
        session: &Session,
        username: &str,
        password: &str,
    ) -> Result<AuthenticationResult> {
        let body = json!({
            "username": username,
            "Pw": password,
        });
        let auth = HeaderValue::from_str(&session.auth_header_value())
            .context("building Jellyfin authorization header")?;
        let res = self
            .http()
            .await
            .post(session.url("/Users/AuthenticateByName"))
            .header(AUTHORIZATION, auth)
            .json(&body)
            .send()
            .await
            .context("contacting server")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            bail!("Invalid username or password");
        }
        res.error_for_status()
            .context("authenticating")?
            .json::<AuthenticationResult>()
            .await
            .context("parsing authentication result")
    }

    pub async fn quick_connect_enabled(&self, session: &Session) -> Result<bool> {
        self.send_authed(
            session,
            None,
            Method::GET,
            "/QuickConnect/Enabled",
            |req| req,
            "checking Quick Connect availability",
        )
        .await?
        .json()
        .await
        .context("parsing Quick Connect availability")
    }

    pub async fn quick_connect_initiate(&self, session: &Session) -> Result<QuickConnectResult> {
        let result: QuickConnectResult = self
            .send_authed(
                session,
                None,
                Method::POST,
                "/QuickConnect/Initiate",
                |req| req,
                "starting Quick Connect",
            )
            .await?
            .json()
            .await
            .context("parsing Quick Connect code")?;
        anyhow::ensure!(
            result.secret.as_deref().is_some_and(|s| !s.is_empty()),
            "server did not return a Quick Connect secret"
        );
        anyhow::ensure!(
            result.code.as_deref().is_some_and(|s| !s.is_empty()),
            "server did not return a Quick Connect code"
        );
        Ok(result)
    }

    pub async fn quick_connect_status(
        &self,
        session: &Session,
        secret: &str,
    ) -> Result<QuickConnectResult> {
        // Jellyfin requires this one-time secret as a query parameter. Strip
        // request URLs from errors so it cannot appear in diagnostics.
        let auth = HeaderValue::from_str(&session.auth_header_value())
            .context("building Jellyfin authorization header")?;
        self.http()
            .await
            .get(session.url("/QuickConnect/Connect"))
            .header(AUTHORIZATION, auth)
            .query(&[("secret", secret)])
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("waiting for Quick Connect approval")?
            .error_for_status()
            .map_err(reqwest::Error::without_url)
            .context("waiting for Quick Connect approval")?
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("parsing Quick Connect approval")
    }

    pub async fn authenticate_quick_connect(
        &self,
        session: &Session,
        secret: &str,
    ) -> Result<AuthenticationResult> {
        self.send_authed(
            session,
            None,
            Method::POST,
            "/Users/AuthenticateWithQuickConnect",
            |req| req.json(&json!({"Secret": secret})),
            "signing in with Quick Connect",
        )
        .await?
        .json()
        .await
        .context("parsing Quick Connect authentication")
    }

    pub fn build_url(&self, url: &str) -> String {
        self.snapshot().url(url)
    }

    /// Resolve a server-supplied URL without allowing credentials to leave the
    /// active Jellyfin origin or escape the configured base path.
    pub fn sanitize_server_url(&self, url: &str) -> Result<String> {
        let session = self.snapshot();
        Self::sanitize_server_url_for(&session, url)
    }

    /// Resolve a server-supplied URL against an immutable `Session` snapshot.
    pub fn sanitize_server_url_for(session: &Session, raw: &str) -> Result<String> {
        let raw = raw.trim();
        anyhow::ensure!(!raw.is_empty(), "server URL is empty");
        let base = reqwest::Url::parse(&session.base_url)
            .context("active Jellyfin server URL is invalid")?;
        anyhow::ensure!(
            matches!(base.scheme(), "http" | "https"),
            "active Jellyfin server URL must use HTTP or HTTPS"
        );
        let base_path = base.path().trim_end_matches('/');

        let mut candidate = match reqwest::Url::parse(raw) {
            Ok(candidate) => candidate,
            Err(_) if raw.starts_with("//") => base.join(raw).context("server URL is invalid")?,
            Err(_) => resolve_relative_server_url(&base, base_path, raw)?,
        };

        if !matches!(candidate.scheme(), "http" | "https")
            || base.scheme() != candidate.scheme()
            || base.host() != candidate.host()
            || base.port_or_known_default() != candidate.port_or_known_default()
            || !candidate.username().is_empty()
            || candidate.password().is_some()
        {
            bail!("server URL is not served by the active Jellyfin server");
        }
        if !path_within_base(candidate.path(), base_path) {
            bail!("server URL escapes the configured Jellyfin base path");
        }

        candidate.set_fragment(None);
        let query: Vec<_> = candidate
            .query_pairs()
            .filter(|(key, _)| !credential_query_key(key))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        candidate.set_query(None);
        if !query.is_empty() {
            candidate
                .query_pairs_mut()
                .extend_pairs(query.iter().map(|(key, value)| (key, value)));
        }
        Ok(candidate.to_string())
    }

    pub async fn views(&self) -> Result<Vec<BaseItemDto>> {
        let (session, generation) = self.snapshot_with_generation();
        self.views_with_generation(&session, Some(generation)).await
    }

    pub async fn views_with(&self, session: &Session) -> Result<Vec<BaseItemDto>> {
        self.views_with_generation(session, None).await
    }

    async fn views_with_generation(
        &self,
        session: &Session,
        generation: Option<u64>,
    ) -> Result<Vec<BaseItemDto>> {
        let user_id = encode_path_segment(require_user_id(session)?);
        let r = self
            .send_authed(
                session,
                generation,
                Method::GET,
                &format!("/Users/{user_id}/Views"),
                |req| req.query(&[("ImageTypeLimit", "1"), ("EnableImageTypes", "Primary")]),
                "fetching views",
            )
            .await?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing views")?;
        Ok(r.items
            .unwrap_or_default()
            .into_iter()
            .filter(|view| view.is_video_library())
            .collect())
    }

    pub async fn query_items(&self, query: &ItemsQuery<'_>) -> Result<Vec<BaseItemDto>> {
        self.query_items_inner(query, false)
            .await
            .map(|(items, _)| items)
    }

    pub async fn query_items_with_total(
        &self,
        params: &ItemsQuery<'_>,
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        self.query_items_inner(params, true).await
    }

    async fn query_items_inner(
        &self,
        params: &ItemsQuery<'_>,
        include_total_record_count: bool,
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        let (session, generation) = self.snapshot_with_generation();
        let mut params = params.clone();
        if params.enable_total_record_count.is_none() {
            params.enable_total_record_count = Some(include_total_record_count);
        }
        self.query_items_with_session(&session, generation, &params)
            .await
    }

    pub async fn query_items_with_session(
        &self,
        session: &Session,
        generation: u64,
        params: &ItemsQuery<'_>,
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        let user_id = encode_path_segment(require_user_id(session)?);
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(ids) = params.ids {
            query.push(("Ids", ids.to_string()));
        }
        if let Some(p) = params.parent_id {
            query.push(("ParentId", p.to_string()));
        }
        if !params.item_types.is_empty() {
            query.push(("IncludeItemTypes", params.item_types.join(",")));
        }
        query.push(("Recursive", params.recursive.to_string()));
        if let Some(s) = params.sort_by {
            query.push(("SortBy", s.to_string()));
        }
        if let Some(s) = params.sort_order {
            query.push(("SortOrder", s.to_string()));
        }
        if let Some(f) = params.filters {
            query.push(("Filters", f.to_string()));
        }
        if let Some(t) = params.search_term {
            query.push(("searchTerm", t.to_string()));
        }
        if let Some(m) = params.min_date_last_saved {
            query.push(("MinDateLastSaved", m.to_string()));
        }
        if let Some(f) = params.fields {
            query.push(("Fields", f.to_string()));
        }
        if let Some(i) = params.start_index {
            query.push(("StartIndex", i.to_string()));
        }
        if let Some(l) = params.limit {
            query.push(("Limit", l.to_string()));
        }
        let enable_total = params.enable_total_record_count.unwrap_or(false);
        query.push(("EnableTotalRecordCount", enable_total.to_string()));
        query.push(("ImageTypeLimit", "1".to_string()));
        query.push(("EnableImageTypes", IMAGE_TYPES_LIST.to_string()));
        let r = self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                &format!("/Users/{user_id}/Items"),
                |req| req.query(&query),
                "listing items",
            )
            .await?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing item list")?;
        let items = r.items.unwrap_or_default();
        let total = r
            .total_record_count
            .and_then(|total| usize::try_from(total).ok())
            .unwrap_or(items.len());
        Ok((items, total))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn items(
        &self,
        parent_id: Option<&str>,
        item_types: &[&str],
        recursive: bool,
        sort_by: Option<&str>,
        sort_order: Option<&str>,
        filters: Option<&str>,
        search_term: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Vec<BaseItemDto>> {
        self.query_items(&ItemsQuery {
            parent_id,
            item_types,
            recursive,
            sort_by,
            sort_order,
            filters,
            search_term,
            start_index: None,
            limit,
            ..Default::default()
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn items_with_total(
        &self,
        parent_id: Option<&str>,
        item_types: &[&str],
        recursive: bool,
        sort_by: Option<&str>,
        sort_order: Option<&str>,
        filters: Option<&str>,
        search_term: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        self.query_items_with_total(&ItemsQuery {
            parent_id,
            item_types,
            recursive,
            sort_by,
            sort_order,
            filters,
            search_term,
            start_index: None,
            limit,
            ..Default::default()
        })
        .await
    }

    pub async fn search_hints(
        &self,
        session: &Session,
        generation: u64,
        query: &str,
        limit: u32,
    ) -> Result<(Vec<BaseItemDto>, usize)> {
        let user_id = require_user_id(session)?;
        let result = self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                "/Search/Hints",
                |req| {
                    req.query(&[
                        ("userId", user_id.to_string()),
                        ("searchTerm", query.to_string()),
                        ("limit", limit.to_string()),
                        ("includeItemTypes", LIBRARY_BROWSE_ITEM_TYPES.join(",")),
                        ("includeMedia", "true".to_string()),
                        ("includePeople", "false".to_string()),
                        ("includeGenres", "false".to_string()),
                        ("includeStudios", "false".to_string()),
                        ("includeArtists", "false".to_string()),
                    ])
                },
                "searching hints",
            )
            .await?
            .json::<SearchHintResult>()
            .await
            .context("parsing search hints")?;
        let items: Vec<BaseItemDto> = result
            .search_hints
            .unwrap_or_default()
            .into_iter()
            .map(SearchHint::into_base_item_dto)
            .filter(|item| {
                item.id.as_deref().is_some_and(|id| !id.is_empty())
                    && LIBRARY_BROWSE_ITEM_TYPES.contains(&item.item_type())
            })
            .collect();
        let total = result
            .total_record_count
            .and_then(|total| usize::try_from(total).ok())
            .unwrap_or(items.len());
        Ok((items, total))
    }

    pub async fn search_items(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<(u64, Vec<BaseItemDto>, usize)> {
        let (session, generation) = self.snapshot_with_generation();
        let user_id = encode_path_segment(require_user_id(&session)?);
        let result = self
            .send_authed(
                &session,
                Some(generation),
                Method::GET,
                &format!("/Users/{user_id}/Items"),
                |req| {
                    req.query(&[
                        ("IncludeItemTypes", LIBRARY_BROWSE_ITEM_TYPES.join(",")),
                        ("Recursive", "true".to_string()),
                        ("SearchTerm", query.to_string()),
                        ("Limit", limit.to_string()),
                        ("EnableTotalRecordCount", "true".to_string()),
                        ("ImageTypeLimit", "1".to_string()),
                        ("EnableImageTypes", IMAGE_TYPES_LIST.to_string()),
                    ])
                },
                "searching items",
            )
            .await?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing search results")?;
        let items = result.items.unwrap_or_default();
        let total = result
            .total_record_count
            .and_then(|total| usize::try_from(total).ok())
            .unwrap_or(items.len());
        Ok((generation, items, total))
    }

    pub async fn item(&self, item_id: &str, fields: &str) -> Result<BaseItemDto> {
        let (session, generation) = self.snapshot_with_generation();
        self.item_with(&session, generation, item_id, fields).await
    }

    pub async fn item_with(
        &self,
        session: &Session,
        generation: u64,
        item_id: &str,
        fields: &str,
    ) -> Result<BaseItemDto> {
        let user_id = encode_path_segment(require_user_id(session)?);
        let item_id = encode_path_segment(item_id);
        let mut item = self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                &format!("/Users/{user_id}/Items/{item_id}"),
                |req| req.query(&[("Fields", fields)]),
                "fetching item",
            )
            .await?
            .json::<BaseItemDto>()
            .await
            .context("parsing item")?;
        item.trickplay_loaded = fields
            .split(',')
            .any(|field| field.trim().eq_ignore_ascii_case("Trickplay"));
        Ok(item)
    }

    pub async fn latest(
        &self,
        parent_id: Option<&str>,
        limit: u32,
        item_types: &[&str],
    ) -> Result<Vec<BaseItemDto>> {
        let (session, generation) = self.snapshot_with_generation();
        let user_id = encode_path_segment(require_user_id(&session)?);
        let mut query: Vec<(&str, String)> = vec![
            ("Limit", limit.to_string()),
            ("ImageTypeLimit", "1".to_string()),
            ("EnableImageTypes", IMAGE_TYPES_HOME.to_string()),
        ];
        if !item_types.is_empty() {
            query.push(("IncludeItemTypes", item_types.join(",")));
        }
        if let Some(p) = parent_id {
            query.push(("ParentId", p.to_string()));
        }
        self.send_authed(
            &session,
            Some(generation),
            Method::GET,
            &format!("/Users/{user_id}/Items/Latest"),
            |req| req.query(&query),
            "fetching latest items",
        )
        .await?
        .json::<Vec<BaseItemDto>>()
        .await
        .context("parsing latest items")
    }

    pub async fn continue_watching(&self, limit: u32) -> Result<Vec<BaseItemDto>> {
        let (session, generation) = self.snapshot_with_generation();
        let user_id = encode_path_segment(require_user_id(&session)?);
        let query = [
            ("Limit", limit.to_string()),
            ("MediaTypes", "Video".to_string()),
            ("EnableTotalRecordCount", "false".to_string()),
            ("ImageTypeLimit", "1".to_string()),
            ("EnableImageTypes", IMAGE_TYPES_HOME.to_string()),
        ];
        let result = self
            .send_authed(
                &session,
                Some(generation),
                Method::GET,
                &format!("/Users/{user_id}/Items/Resume"),
                |req| req.query(&query),
                "fetching continue watching",
            )
            .await?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing continue watching")?;
        Ok(result.items.unwrap_or_default())
    }

    pub async fn next_up(&self, limit: u32) -> Result<Vec<BaseItemDto>> {
        self.next_up_inner(None, limit).await
    }

    pub async fn next_up_for_series(
        &self,
        series_id: &str,
        limit: u32,
    ) -> Result<Vec<BaseItemDto>> {
        self.next_up_inner(Some(series_id), limit).await
    }

    async fn next_up_inner(&self, series_id: Option<&str>, limit: u32) -> Result<Vec<BaseItemDto>> {
        let (session, generation) = self.snapshot_with_generation();
        let user_id = require_user_id(&session)?;
        let mut query = vec![
            ("UserId", user_id.to_string()),
            ("Limit", limit.to_string()),
            ("Fields", FIELD_INFO.to_string()),
            ("EnableUserData", "true".to_string()),
            ("EnableTotalRecordCount", "false".to_string()),
            ("ImageTypeLimit", "1".to_string()),
            (
                "EnableImageTypes",
                if series_id.is_some() {
                    "Primary"
                } else {
                    IMAGE_TYPES_HOME
                }
                .to_string(),
            ),
        ];
        if let Some(series_id) = series_id {
            query.push(("SeriesId", series_id.to_string()));
        }
        let result = self
            .send_authed(
                &session,
                Some(generation),
                Method::GET,
                "/Shows/NextUp",
                |req| req.query(&query),
                "fetching next up",
            )
            .await?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing next up")?;
        Ok(result.items.unwrap_or_default())
    }

    async fn query_items_with(
        &self,
        session: &Session,
        generation: u64,
        path: &str,
        query: &[(&str, &str)],
        ctx: &str,
    ) -> Result<Vec<BaseItemDto>> {
        let result: QueryResult<BaseItemDto> = self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                path,
                |r| r.query(query),
                ctx,
            )
            .await?
            .json()
            .await
            .with_context(|| ctx.to_string())?;
        Ok(result.items.unwrap_or_default())
    }

    pub async fn next_up_for_series_with(
        &self,
        session: &Session,
        generation: u64,
        series_id: &str,
        limit: u32,
    ) -> Result<Vec<BaseItemDto>> {
        let limit_str = limit.to_string();
        self.query_items_with(
            session,
            generation,
            "/Shows/NextUp",
            &[
                ("UserId", require_user_id(session)?),
                ("SeriesId", series_id),
                ("Limit", &limit_str),
                (
                    "Fields",
                    "Overview,ParentId,PrimaryImageAspectRatio,Trickplay",
                ),
                ("EnableUserData", "true"),
                ("ImageTypeLimit", "1"),
            ],
            "fetching series next up",
        )
        .await
    }

    pub async fn first_episode_with(
        &self,
        session: &Session,
        generation: u64,
        parent_id: &str,
        recursive: bool,
        unplayed_only: bool,
    ) -> Result<Option<BaseItemDto>> {
        let user_id = encode_path_segment(require_user_id(session)?);
        let sort = if recursive {
            "ParentIndexNumber,IndexNumber"
        } else {
            "IndexNumber"
        };
        let mut query = vec![
            ("ParentId", parent_id),
            ("IncludeItemTypes", "Episode"),
            ("SortBy", sort),
            ("SortOrder", "Ascending"),
            ("Limit", "1"),
            ("Fields", "Trickplay"),
            ("EnableUserData", "true"),
        ];
        if recursive {
            query.push(("Recursive", "true"));
        }
        if unplayed_only {
            query.push(("Filters", "IsUnplayed"));
        }
        Ok(self
            .query_items_with(
                session,
                generation,
                &format!("/Users/{user_id}/Items"),
                &query,
                "fetching first episode",
            )
            .await?
            .into_iter()
            .next())
    }

    pub async fn seasons(&self, series_id: &str) -> Result<Vec<BaseItemDto>> {
        let (session, generation) = self.snapshot_with_generation();
        self.seasons_with(&session, generation, series_id).await
    }

    pub async fn seasons_with(
        &self,
        session: &Session,
        generation: u64,
        series_id: &str,
    ) -> Result<Vec<BaseItemDto>> {
        let series_id = encode_path_segment(series_id);
        let mut query = vec![
            ("fields", FIELD_SEASON.to_string()),
            ("EnableUserData", "true".to_string()),
            ("ImageTypeLimit", "1".to_string()),
            ("EnableImageTypes", "Primary".to_string()),
        ];
        if let Some(id) = session.user_id.as_ref().filter(|id| !id.is_empty()) {
            query.push(("UserId", id.clone()));
        }
        let r = self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                &format!("/Shows/{series_id}/Seasons"),
                |req| req.query(&query),
                "fetching seasons",
            )
            .await?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing seasons")?;
        Ok(r.items.unwrap_or_default())
    }

    pub async fn episodes(
        &self,
        series_id: &str,
        season_id: Option<&str>,
    ) -> Result<Vec<BaseItemDto>> {
        let (session, generation) = self.snapshot_with_generation();
        self.episodes_with(&session, generation, series_id, season_id)
            .await
    }

    pub async fn episodes_with(
        &self,
        session: &Session,
        generation: u64,
        series_id: &str,
        season_id: Option<&str>,
    ) -> Result<Vec<BaseItemDto>> {
        self.episodes_with_fields(
            session,
            generation,
            series_id,
            season_id,
            FIELD_EPISODE,
            true,
        )
        .await
    }

    pub async fn episodes_for_playback(
        &self,
        series_id: &str,
        season_id: Option<&str>,
    ) -> Result<Vec<BaseItemDto>> {
        let (session, generation) = self.snapshot_with_generation();
        self.episodes_for_playback_with(&session, generation, series_id, season_id)
            .await
    }

    pub async fn episodes_for_playback_with(
        &self,
        session: &Session,
        generation: u64,
        series_id: &str,
        season_id: Option<&str>,
    ) -> Result<Vec<BaseItemDto>> {
        if season_id.is_none() {
            let user_id = encode_path_segment(require_user_id(session)?);
            let result = self
                .send_authed(
                    session,
                    Some(generation),
                    Method::GET,
                    &format!("/Users/{user_id}/Items"),
                    |req| {
                        req.query(&[
                            ("ParentId", series_id),
                            ("IncludeItemTypes", "Episode"),
                            ("Recursive", "true"),
                            ("SortBy", "ParentIndexNumber,IndexNumber"),
                            ("SortOrder", "Ascending"),
                            ("Fields", FIELD_PLAYBACK),
                            ("EnableTotalRecordCount", "false"),
                            ("EnableImages", "false"),
                        ])
                    },
                    "fetching series episodes",
                )
                .await?
                .json::<QueryResult<BaseItemDto>>()
                .await
                .context("parsing series episodes")?;
            return Ok(result.items.unwrap_or_default());
        }
        self.episodes_with_fields(
            session,
            generation,
            series_id,
            season_id,
            FIELD_PLAYBACK,
            false,
        )
        .await
    }

    async fn episodes_with_fields(
        &self,
        session: &Session,
        generation: u64,
        series_id: &str,
        season_id: Option<&str>,
        fields: &str,
        include_images: bool,
    ) -> Result<Vec<BaseItemDto>> {
        let series_id = encode_path_segment(series_id);
        let mut query: Vec<(&str, String)> = vec![
            ("fields", fields.to_string()),
            ("EnableUserData", "true".to_string()),
        ];
        if include_images {
            query.push(("ImageTypeLimit", "1".to_string()));
            query.push(("EnableImageTypes", IMAGE_TYPES_LIST.to_string()));
        } else {
            query.push(("EnableImages", "false".to_string()));
        }
        if let Some(id) = session.user_id.as_ref().filter(|id| !id.is_empty()) {
            query.push(("UserId", id.clone()));
        }
        if let Some(s) = season_id {
            query.push(("seasonId", s.to_string()));
        }
        let r = self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                &format!("/Shows/{series_id}/Episodes"),
                |req| req.query(&query),
                "fetching episodes",
            )
            .await?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing episodes")?;
        Ok(r.items.unwrap_or_default())
    }

    // -- Playback negotiation -------------------------------------------

    pub async fn playback_info(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
        audio_stream_index: Option<i64>,
        subtitle_stream_index: Option<i64>,
        subtitle_off: bool,
    ) -> Result<PlaybackInfo> {
        let (session, generation) = self.snapshot_with_generation();
        self.playback_info_with(
            &session,
            generation,
            item_id,
            media_source_id,
            audio_stream_index,
            subtitle_stream_index,
            subtitle_off,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn playback_info_with(
        &self,
        session: &Session,
        generation: u64,
        item_id: &str,
        media_source_id: Option<&str>,
        audio_stream_index: Option<i64>,
        subtitle_stream_index: Option<i64>,
        subtitle_off: bool,
    ) -> Result<PlaybackInfo> {
        let item_id = encode_path_segment(item_id);
        let mut body = json!({
            "UserId": session.user_id.as_deref().unwrap_or_default(),
            "IsPlayback": true,
            "AutoOpenLiveStream": true,
            "DeviceProfile": device_profile(),
        });
        if let Some(src) = media_source_id {
            body["MediaSourceId"] = json!(src);
        }
        if let Some(audio) = audio_stream_index {
            body["AudioStreamIndex"] = json!(audio);
        }
        if subtitle_off {
            body["SubtitleStreamIndex"] = json!(-1);
        } else if let Some(subtitle) = subtitle_stream_index {
            body["SubtitleStreamIndex"] = json!(subtitle);
        }
        self.send_authed(
            session,
            Some(generation),
            Method::POST,
            &format!("/Items/{item_id}/PlaybackInfo"),
            |req| {
                req.header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                    .json(&body)
            },
            "requesting playback info",
        )
        .await?
        .json::<PlaybackInfo>()
        .await
        .context("parsing playback info")
    }

    // -- Playback reporting ---------------------------------------------

    pub async fn report_playing(&self, payload: serde_json::Value) -> Result<()> {
        let (session, generation) = self.snapshot_with_generation();
        self.report_playing_with(&session, generation, payload)
            .await
    }

    pub async fn report_playing_with(
        &self,
        session: &Session,
        generation: u64,
        payload: serde_json::Value,
    ) -> Result<()> {
        self.post_json_with(session, generation, "/Sessions/Playing", payload)
            .await
    }

    pub async fn report_progress(&self, payload: serde_json::Value) -> Result<()> {
        let (session, generation) = self.snapshot_with_generation();
        self.report_progress_with(&session, generation, payload)
            .await
    }

    pub async fn report_progress_with(
        &self,
        session: &Session,
        generation: u64,
        payload: serde_json::Value,
    ) -> Result<()> {
        self.post_json_with(session, generation, "/Sessions/Playing/Progress", payload)
            .await
    }

    pub async fn report_stopped(&self, payload: serde_json::Value) -> Result<()> {
        let (session, generation) = self.snapshot_with_generation();
        self.report_stopped_with(&session, generation, payload)
            .await
    }

    pub async fn report_stopped_with(
        &self,
        session: &Session,
        generation: u64,
        payload: serde_json::Value,
    ) -> Result<()> {
        self.post_json_with(session, generation, "/Sessions/Playing/Stopped", payload)
            .await
    }

    async fn post_json_with(
        &self,
        session: &Session,
        generation: u64,
        path: &str,
        payload: serde_json::Value,
    ) -> Result<()> {
        let context_msg = format!("posting {path}");
        self.send_authed(
            session,
            Some(generation),
            Method::POST,
            path,
            |req| {
                req.header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                    .json(&payload)
            },
            &context_msg,
        )
        .await?;
        Ok(())
    }

    pub async fn mark_watched(&self, item_id: &str, watched: bool) -> Result<UserDataDto> {
        let (session, generation) = self.snapshot_with_generation();
        let user_id = encode_path_segment(require_user_id(&session)?);
        let raw_item_id = item_id.to_string();
        let item_id = encode_path_segment(item_id);
        let path = format!("/Users/{user_id}/PlayedItems/{item_id}");
        let (method, context_msg) = if watched {
            (Method::POST, "marking watched")
        } else {
            (Method::DELETE, "marking unwatched")
        };
        let bytes = self
            .send_authed(
                &session,
                Some(generation),
                method,
                &path,
                |req| req,
                context_msg,
            )
            .await?
            .bytes()
            .await
            .context("reading watched state response")?;
        let mut user_data =
            serde_json::from_slice::<UserDataDto>(&bytes).unwrap_or_else(|_| UserDataDto {
                played: Some(watched),
                playback_position_ticks: watched.then_some(0),
                ..Default::default()
            });
        if user_data.played.is_none() {
            user_data.played = Some(watched);
        }
        self.emit_local_user_data_changed_if_current(generation, raw_item_id, user_data.clone());
        Ok(user_data)
    }

    // -- Images & raw bytes ---------------------------------------------

    /// Fetch image bytes for an item image type.
    pub async fn image_bytes(
        &self,
        item_id: &str,
        kind: &str,
        tag: Option<&str>,
        max_width: u32,
    ) -> Result<Bytes> {
        let (session, generation) = self.snapshot_with_generation();
        self.image_bytes_with(&session, generation, item_id, kind, tag, max_width)
            .await
    }

    pub async fn image_bytes_with(
        &self,
        session: &Session,
        generation: u64,
        item_id: &str,
        kind: &str,
        tag: Option<&str>,
        max_width: u32,
    ) -> Result<Bytes> {
        let item_id = encode_path_segment(item_id);
        let kind = encode_path_segment(kind);
        let mut query: Vec<(&str, String)> = vec![
            ("maxWidth", max_width.to_string()),
            ("format", "Webp".to_string()),
            ("quality", "85".to_string()),
        ];
        if let Some(t) = tag {
            query.push(("tag", t.to_string()));
        }
        let bytes = self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                &format!("/Items/{item_id}/Images/{kind}"),
                |req| req.query(&query),
                "fetching image",
            )
            .await?
            .bytes()
            .await?;
        Ok(bytes)
    }

    pub async fn chapter_image_bytes_with(
        &self,
        session: &Session,
        generation: u64,
        item_id: &str,
        chapter_index: usize,
        tag: Option<&str>,
        max_width: u32,
    ) -> Result<Vec<u8>> {
        let width = max_width.to_string();
        let mut query = vec![("maxWidth", width.as_str())];
        if let Some(t) = tag.filter(|t| !t.is_empty()) {
            query.push(("tag", t));
        }
        Ok(self
            .send_authed(
                session,
                Some(generation),
                Method::GET,
                &format!(
                    "/Items/{}/Images/Chapter/{chapter_index}",
                    encode_path_segment(item_id)
                ),
                |req| req.query(&query),
                "fetching chapter image",
            )
            .await?
            .bytes()
            .await?
            .to_vec())
    }

    pub fn trickplay_tile_path(
        item_id: &str,
        media_source_id: &str,
        width: i64,
        tile_index: i64,
    ) -> String {
        let item_id = encode_path_segment(item_id);
        let source_id = encode_path_segment(media_source_id);
        format!("/Videos/{item_id}/Trickplay/{width}/{tile_index}.jpg?MediaSourceId={source_id}")
    }

    /// Fetch raw bytes from an arbitrary endpoint (used for trickplay tiles).
    pub async fn get_bytes(&self, path: &str) -> Result<Bytes> {
        let (session, generation) = self.snapshot_with_generation();
        self.get_bytes_with(&session, generation, path).await
    }

    pub async fn get_bytes_with(
        &self,
        session: &Session,
        generation: u64,
        path: &str,
    ) -> Result<Bytes> {
        let url = Self::sanitize_server_url_for(session, path)?;
        let bytes = self
            .send_authed_url(
                session,
                Some(generation),
                Method::GET,
                url,
                |req| req,
                "fetching bytes",
            )
            .await?
            .bytes()
            .await?;
        Ok(bytes)
    }
}

fn require_user_id(session: &Session) -> Result<&str> {
    session
        .user_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .context("missing Jellyfin user ID")
}

fn sanitize_header_param(value: &str) -> String {
    value
        .chars()
        .filter(|&c| !c.is_control() && c != '"' && c != '\\')
        .collect()
}

pub(crate) fn encode_path_segment(segment: &str) -> String {
    if segment == "." || segment == ".." {
        return segment.replace('.', "%2E");
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn path_within_base(path: &str, base_path: &str) -> bool {
    if base_path.is_empty() {
        return true;
    }
    path == base_path
        || path
            .strip_prefix(base_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn decode_dot_segment(seg: &str) -> String {
    // Decode %2e/%2E sequences to catch obfuscated "." / ".." traversal.
    let bytes = seg.as_bytes();
    let mut out = String::with_capacity(seg.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    if val == b'.' {
                        out.push('.');
                        i += 3;
                        continue;
                    }
                }
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn validate_no_escaping_traversal(raw_path: &str) -> Result<()> {
    anyhow::ensure!(
        !raw_path.contains('\\'),
        "server URL contains invalid path separator"
    );
    let mut depth: isize = 0;
    for seg in raw_path.split('/') {
        let decoded = decode_dot_segment(seg);
        if decoded.is_empty() || decoded == "." {
            continue;
        }
        if decoded == ".." {
            depth -= 1;
            if depth < 0 {
                bail!("server URL contains escaping path traversal");
            }
        } else {
            depth += 1;
        }
    }
    Ok(())
}

fn resolve_relative_server_url(
    base: &reqwest::Url,
    base_path: &str,
    raw: &str,
) -> Result<reqwest::Url> {
    let raw_path = raw.split(['?', '#']).next().unwrap_or("");
    let mut origin = base.clone();
    origin.set_path("");
    origin.set_query(None);
    origin.set_fragment(None);

    if !base_path.is_empty() && path_within_base(raw_path, base_path) {
        let tail = raw_path.strip_prefix(base_path).unwrap_or("");
        validate_no_escaping_traversal(tail)?;
        origin.join(raw).context("server URL is invalid")
    } else {
        validate_no_escaping_traversal(raw_path)?;
        let mut base_dir = origin;
        base_dir.set_path(&format!("{base_path}/"));
        let trimmed = raw.trim_start_matches('/');
        base_dir.join(trimmed).context("server URL is invalid")
    }
}

fn credential_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "apikey"
            | "api_key"
            | "api-key"
            | "accesstoken"
            | "access_token"
            | "access-token"
            | "token"
            | "secret"
            | "x-emby-token"
            | "x_emby_token"
            | "x-mediabrowser-token"
            | "x_mediabrowser_token"
    )
}

async fn public_info_client() -> reqwest::Client {
    static CLIENT: tokio::sync::OnceCell<reqwest::Client> = tokio::sync::OnceCell::const_new();
    CLIENT
        .get_or_init(|| async {
            tokio::task::spawn_blocking(|| build_http_client(Duration::from_secs(10)))
                .await
                .expect("building public info client")
        })
        .await
        .clone()
}

/// Validate that a base URL points at a reachable Jellyfin server.
pub async fn check_public_info(base_url: &str) -> Result<PublicInfo> {
    let mut parsed = reqwest::Url::parse(base_url.trim()).context("server URL is invalid")?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "server URL must use HTTP or HTTPS"
    );
    parsed.set_query(None);
    parsed.set_fragment(None);
    let target = format!(
        "{}/System/Info/Public",
        parsed.as_str().trim_end_matches('/')
    );
    let res = public_info_client()
        .await
        .get(target)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("contacting server")?;
    let info: PublicInfo = res.json().await.context("parsing server info")?;
    Ok(info)
}
