use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
};

use anyhow::{bail, Context, Result};
use futures::{SinkExt, StreamExt};
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

pub mod models;
#[cfg(test)]
pub(crate) mod session_contract_tests;
use self::models::*;
use crate::config::{CLIENT_NAME, CLIENT_VERSION, DEVICE_NAME};

pub const FIELD_INFO: &str = "Path,Genres,SortName,Studios,Writer,Taglines,LocalTrailerCount,OfficialRating,CumulativeRunTimeTicks,ItemCounts,Metascore,AirTime,DateCreated,People,Overview,CriticRating,CriticRatingSummary,Etag,ShortOverview,ProductionLocations,Tags,ProviderIds,ParentId,RemoteTrailers,SpecialEpisodeNumbers,MediaSources,VoteCount,RecursiveItemCount,PrimaryImageAspectRatio";
pub const FIELD_BASIC: &str = "Etag";
pub const FIELD_DETAIL: &str = "Path,Mediasources,MediaStreams,Overview,Chapters,Trickplay,People,Studios,Genres,Taglines,ProviderIds,CriticRating,CommunityRating,OfficialRating,ProductionLocations,RunTimeTicks,DateCreated,PremiereDate,ParentId,ParentBackdropItemId,SeriesId,SeasonId,SeriesName,SeasonName,IndexNumber,ParentIndexNumber,Container,ImageTags,RecursiveItemCount,Episodes";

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

    pub fn auth_header_value(&self) -> String {
        let token = self.token.as_deref().unwrap_or("");
        format!(
            "MediaBrowser Client=\"{}\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\", Token=\"{}\"",
            CLIENT_NAME, DEVICE_NAME, self.device_id, CLIENT_VERSION, token
        )
    }

    /// Absolute URL for an API path (path expected to start with `/`).
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }
}

/// The raw client state, protected by a mutex.
#[derive(Clone)]
pub struct Client {
    pub session: Session,
    pub http: reqwest::Client,
    generation: u64,
    websocket_generation: Option<u64>,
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
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("building http client"),
            generation: 0,
            websocket_generation: None,
        }
    }
}

/// The shareable API handle used from async tasks.
#[derive(Clone)]
pub struct Api {
    pub inner: Arc<Mutex<Client>>,
    /// Sender for events bubbling up to the UI main loop.
    pub events: mpsc::UnboundedSender<ApiEvent>,
}

#[derive(Debug, Clone)]
pub enum ApiEvent {
    Connected(Session),
    AuthFailed(u64),
    ContentChanged,
    LocalContentChanged,
    WebSocketConnected,
}

impl Api {
    pub fn new(client: Client) -> (Api, mpsc::UnboundedReceiver<ApiEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Api {
                inner: Arc::new(Mutex::new(client)),
                events: tx,
            },
            rx,
        )
    }

    pub fn snapshot(&self) -> Session {
        self.inner.lock().unwrap().session.clone()
    }

    pub(crate) fn snapshot_with_generation(&self) -> (Session, u64) {
        let client = self.inner.lock().unwrap();
        (client.session.clone(), client.generation)
    }

    pub fn set_session(&self, session: Session) {
        let mut c = self.inner.lock().unwrap();
        c.session = session;
        c.generation = c.generation.wrapping_add(1);
        c.websocket_generation = None;
    }

    fn emit_auth_failed_if_current(&self, generation: u64) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self.events.send(ApiEvent::AuthFailed(generation));
        }
    }

    pub fn generation(&self) -> u64 {
        self.snapshot_with_generation().1
    }

    pub fn emit_content_changed_if_current(&self, generation: u64) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self.events.send(ApiEvent::ContentChanged);
        }
    }

    pub fn emit_local_content_changed(&self) {
        let _ = self.events.send(ApiEvent::LocalContentChanged);
    }

    fn emit_websocket_connected_if_current(&self, generation: u64) {
        if self.snapshot_with_generation().1 == generation {
            let _ = self.events.send(ApiEvent::WebSocketConnected);
        }
    }

    pub fn is_authenticated(&self) -> bool {
        let session = self.snapshot();
        session.user_id.as_deref().is_some_and(|id| !id.is_empty())
            && session
                .token
                .as_deref()
                .is_some_and(|token| !token.is_empty())
    }

    pub fn is_websocket_connected(&self) -> bool {
        let client = self.inner.lock().unwrap();
        client.websocket_generation == Some(client.generation)
    }

    fn set_websocket_connected_if_current(&self, generation: u64, connected: bool) {
        let mut client = self.inner.lock().unwrap();
        if client.generation == generation {
            client.websocket_generation = connected.then_some(generation);
        }
    }

    /// Keep a single socket for the active session. Credentials are sent in
    /// the HTTP Upgrade header and never added to the WebSocket URL.
    pub async fn websocket_sync_loop(&self) {
        loop {
            if !self.is_authenticated() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            let (session, generation) = self.snapshot_with_generation();
            let was_connected = self.websocket_once(session, generation).await.is_ok();
            self.set_websocket_connected_if_current(generation, false);
            if was_connected {
                self.emit_content_changed_if_current(generation);
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn websocket_once(&self, session: Session, generation: u64) -> Result<()> {
        let mut url = reqwest::Url::parse(&session.url("/socket"))
            .context("active Jellyfin server URL is invalid")?;
        match url.scheme() {
            "http" => url.set_scheme("ws").expect("valid WebSocket scheme"),
            "https" => url.set_scheme("wss").expect("valid WebSocket scheme"),
            _ => bail!("Jellyfin server URL must use HTTP or HTTPS"),
        }
        url.set_query(None);
        let mut request = url
            .as_str()
            .into_client_request()
            .context("building Jellyfin WebSocket request")?;
        request.headers_mut().insert(
            "authorization",
            session
                .auth_header_value()
                .parse()
                .context("building Jellyfin WebSocket authorization header")?,
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .context("connecting Jellyfin WebSocket")?;
        self.set_websocket_connected_if_current(generation, true);
        self.emit_websocket_connected_if_current(generation);

        loop {
            tokio::select! {
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if websocket_message_changes_content(&text) {
                            self.emit_content_changed_if_current(generation);
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        socket.send(Message::Pong(payload)).await.context("replying to Jellyfin WebSocket ping")?;
                    }
                    Some(Ok(Message::Close(_))) | None => return Ok(()),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error).context("reading Jellyfin WebSocket"),
                },
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if self.generation() != generation || !self.is_authenticated() {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// A compact view of server content used by the periodic synchronizer.
    /// It covers the shelves rendered on Home without transferring images.
    pub async fn content_fingerprint(&self) -> Result<(u64, u64)> {
        let generation = self.generation();
        let (views, continue_watching, next_up, last_saved) = tokio::try_join!(
            self.views(),
            self.continue_watching(15),
            self.next_up(15),
            self.items(
                None,
                &[],
                true,
                Some("DateLastSaved"),
                Some("Descending"),
                None,
                None,
                Some(1),
            ),
        )?;
        let latest = futures::future::try_join_all(views.iter().filter_map(|view| {
            let id = view.id.clone()?;
            let api = self.clone();
            Some(async move { api.latest(Some(&id), 1, VIDEO_LIBRARY_ITEM_TYPES).await })
        }))
        .await?;
        if self.generation() != generation {
            bail!("session changed while synchronizing content");
        }

        let mut hasher = DefaultHasher::new();
        hash_items(&mut hasher, &views);
        hash_items(&mut hasher, &continue_watching);
        hash_items(&mut hasher, &next_up);
        hash_items(&mut hasher, &last_saved);
        for items in latest {
            hash_items(&mut hasher, &items);
        }
        Ok((generation, hasher.finish()))
    }

    pub fn http(&self) -> reqwest::Client {
        self.inner.lock().unwrap().http.clone()
    }

    // -- Authentication -------------------------------------------------

    pub async fn public_info(&self) -> Result<PublicInfo> {
        let session = self.snapshot();
        check_public_info(&session.base_url).await
    }

    pub async fn authenticate_with(
        &self,
        session: &Session,
        username: &str,
        password: &str,
    ) -> Result<AuthenticationResult> {
        let body = serde_json::json!({
            "username": username,
            "Pw": password,
        });
        let res = self
            .http()
            .post(session.url("/Users/AuthenticateByName"))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .json(&body)
            .send()
            .await
            .context("contacting server")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            bail!("Invalid username or password");
        }
        let result = res
            .error_for_status()
            .context("authenticating")?
            .json::<AuthenticationResult>()
            .await
            .context("parsing authentication result")?;
        Ok(result)
    }

    pub async fn quick_connect_enabled(&self, session: &Session) -> Result<bool> {
        Ok(self
            .http()
            .get(session.url("/QuickConnect/Enabled"))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .send()
            .await
            .context("checking Quick Connect availability")?
            .error_for_status()
            .context("checking Quick Connect availability")?
            .json()
            .await
            .context("parsing Quick Connect availability")?)
    }

    pub async fn quick_connect_initiate(&self, session: &Session) -> Result<QuickConnectResult> {
        let result: QuickConnectResult = self
            .http()
            .post(session.url("/QuickConnect/Initiate"))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .send()
            .await
            .context("starting Quick Connect")?
            .error_for_status()
            .context("starting Quick Connect")?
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
        self.http()
            .get(session.url("/QuickConnect/Connect"))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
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
        self.http()
            .post(session.url("/Users/AuthenticateWithQuickConnect"))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .json(&json!({"Secret": secret}))
            .send()
            .await
            .context("signing in with Quick Connect")?
            .error_for_status()
            .context("signing in with Quick Connect")?
            .json()
            .await
            .context("parsing Quick Connect authentication")
    }

    pub fn build_url(&self, url: &str) -> String {
        self.snapshot().url(url)
    }

    /// Resolve a server-supplied URL without allowing credentials to leave the
    /// active Jellyfin origin.
    pub fn sanitize_server_url(&self, url: &str) -> Result<String> {
        let session = self.snapshot();
        let base = reqwest::Url::parse(&session.base_url)
            .context("active Jellyfin server URL is invalid")?;
        let candidate = match reqwest::Url::parse(url) {
            Ok(candidate) => candidate,
            Err(_) if url.starts_with("//") => base.join(url).context("server URL is invalid")?,
            Err(_) => {
                reqwest::Url::parse(&session.url(&format!("/{}", url.trim_start_matches('/'))))
                    .context("server URL is invalid")?
            }
        };
        if base.scheme() != candidate.scheme()
            || base.host() != candidate.host()
            || base.port_or_known_default() != candidate.port_or_known_default()
            || !candidate.username().is_empty()
            || candidate.password().is_some()
        {
            bail!("server URL is not served by the active Jellyfin server");
        }
        let query: Vec<_> = candidate
            .query_pairs()
            .filter(|(key, _)| !credential_query_key(key))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let mut candidate = candidate;
        candidate.set_query(None);
        if !query.is_empty() {
            candidate
                .query_pairs_mut()
                .extend_pairs(query.iter().map(|(key, value)| (key, value)));
        }
        Ok(candidate.to_string())
    }

    async fn get_items_raw(
        &self,
        user_id: &str,
        params: &[(&str, String)],
        fields: &str,
        extra: &[(&str, String)],
    ) -> Result<QueryResult<BaseItemDto>> {
        let (_, generation) = self.snapshot_with_generation();
        let mut query: Vec<(&str, String)> = vec![("Fields", fields.to_string())];
        query.extend_from_slice(params);
        query.extend_from_slice(extra);
        let res = self
            .http()
            .get(self.url_with_user(user_id, "/Items"))
            .header(
                AUTHORIZATION,
                self.snapshot().auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&query)
            .send()
            .await
            .context("listing items")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.emit_auth_failed_if_current(generation);
        }
        let r = res
            .error_for_status()
            .context("listing items")?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing item list")?;
        Ok(r)
    }

    pub async fn views(&self) -> Result<Vec<BaseItemDto>> {
        let session = self.snapshot();
        self.views_with(&session).await
    }

    pub async fn views_with(&self, session: &Session) -> Result<Vec<BaseItemDto>> {
        let user_id = session
            .user_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .context("missing Jellyfin user ID")?;
        let res = self
            .http()
            .get(session.url(&format!("/Users/{user_id}/Views")))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .send()
            .await
            .context("fetching views")?;
        let r = res
            .error_for_status()
            .context("fetching views")?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing views")?;
        Ok(r.items
            .unwrap_or_default()
            .into_iter()
            .filter(|view| view.is_video_library())
            .collect())
    }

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
        self.items_with_total(
            parent_id,
            item_types,
            recursive,
            sort_by,
            sort_order,
            filters,
            search_term,
            limit,
        )
        .await
        .map(|(items, _)| items)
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
        let (_, generation) = self.snapshot_with_generation();
        let user_id = self.snapshot().user_id.unwrap_or_default();
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(p) = parent_id {
            query.push(("ParentId", p.to_string()));
        }
        if !item_types.is_empty() {
            let value = item_types.join(",");
            query.push(("IncludeItemTypes", value));
        }
        query.push(("Recursive", recursive.to_string()));
        if let Some(s) = sort_by {
            query.push(("SortBy", s.to_string()));
        }
        if let Some(s) = sort_order {
            query.push(("SortOrder", s.to_string()));
        }
        if let Some(f) = filters {
            query.push(("Filters", f.to_string()));
        }
        if let Some(t) = search_term {
            query.push(("searchTerm", t.to_string()));
        }
        if let Some(l) = limit {
            query.push(("Limit", l.to_string()));
        }
        let res = self
            .http()
            .get(self.url_with_user(&user_id, "/Items"))
            .header(
                AUTHORIZATION,
                self.snapshot().auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&query)
            .send()
            .await
            .context("listing items")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.emit_auth_failed_if_current(generation);
        }
        let r = res
            .error_for_status()
            .context("listing items")?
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

    pub async fn search_items(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<(u64, Vec<BaseItemDto>, usize)> {
        let (session, generation) = self.snapshot_with_generation();
        let user_id = session
            .user_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .context("missing Jellyfin user ID")?;
        let res = self
            .http()
            .get(session.url(&format!("/Users/{user_id}/Items")))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&[
                ("IncludeItemTypes", LIBRARY_BROWSE_ITEM_TYPES.join(",")),
                ("Recursive", "true".to_string()),
                ("SearchTerm", query.to_string()),
                ("Limit", limit.to_string()),
                ("EnableTotalRecordCount", "true".to_string()),
            ])
            .send()
            .await
            .context("searching items")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.emit_auth_failed_if_current(generation);
        }
        let result = res
            .error_for_status()
            .context("searching items")?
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
        let (_, generation) = self.snapshot_with_generation();
        let user_id = self.snapshot().user_id.unwrap_or_default();
        let res = self
            .http()
            .get(self.url_with_user(&user_id, &format!("/Items/{item_id}")))
            .header(
                AUTHORIZATION,
                self.snapshot().auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&[("Fields", fields)])
            .send()
            .await
            .context("fetching item")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.emit_auth_failed_if_current(generation);
        }
        let r = res
            .error_for_status()
            .context("fetching item")?
            .json::<BaseItemDto>()
            .await
            .context("parsing item")?;
        Ok(r)
    }

    pub async fn latest(
        &self,
        parent_id: Option<&str>,
        limit: u32,
        item_types: &[&str],
    ) -> Result<Vec<BaseItemDto>> {
        let (_, generation) = self.snapshot_with_generation();
        let user_id = self.snapshot().user_id.unwrap_or_default();
        let mut query: Vec<(&str, String)> = vec![("Limit", limit.to_string())];
        if !item_types.is_empty() {
            query.push(("IncludeItemTypes", item_types.join(",")));
        }
        if let Some(p) = parent_id {
            query.push(("ParentId", p.to_string()));
        }
        let res = self
            .http()
            .get(self.url_with_user(&user_id, "/Items/Latest"))
            .header(
                AUTHORIZATION,
                self.snapshot().auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&query)
            .send()
            .await
            .context("fetching latest items")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.emit_auth_failed_if_current(generation);
        }
        let r = res
            .error_for_status()
            .context("fetching latest items")?
            .json::<Vec<BaseItemDto>>()
            .await
            .context("parsing latest items")?;
        Ok(r)
    }

    pub async fn continue_watching(&self, limit: u32) -> Result<Vec<BaseItemDto>> {
        self.items(
            None,
            &["Episode", "Movie"],
            true,
            Some("DatePlayed"),
            Some("Descending"),
            Some("IsResumable"),
            None,
            Some(limit),
        )
        .await
    }

    pub async fn next_up(&self, limit: u32) -> Result<Vec<BaseItemDto>> {
        let session = self.snapshot();
        let user_id = session
            .user_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .context("missing Jellyfin user ID")?;
        let query = [
            ("UserId", user_id.to_string()),
            ("Limit", limit.to_string()),
            ("Fields", FIELD_INFO.to_string()),
            ("ImageTypeLimit", "1".to_string()),
        ];
        let res = self
            .http()
            .get(session.url("/Shows/NextUp"))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&query)
            .send()
            .await
            .context("fetching next up")?;
        let result = res
            .error_for_status()
            .context("fetching next up")?
            .json::<QueryResult<BaseItemDto>>()
            .await
            .context("parsing next up")?;
        Ok(result.items.unwrap_or_default())
    }

    pub async fn seasons(&self, series_id: &str) -> Result<Vec<BaseItemDto>> {
        let session = self.snapshot();
        let mut query = vec![
            ("fields", FIELD_INFO.to_string()),
            ("EnableUserData", "true".to_string()),
        ];
        if let Some(id) = session.user_id.as_ref().filter(|id| !id.is_empty()) {
            query.push(("UserId", id.clone()));
        }
        let res = self
            .http()
            .get(session.url(&format!("/Shows/{series_id}/Seasons")))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&query)
            .send()
            .await
            .context("fetching seasons")?;
        let r = res
            .error_for_status()
            .context("fetching seasons")?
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
        self.episodes_with_fields(series_id, season_id, FIELD_INFO)
            .await
    }

    pub async fn episodes_for_playback(
        &self,
        series_id: &str,
        season_id: Option<&str>,
    ) -> Result<Vec<BaseItemDto>> {
        if season_id.is_none() {
            let user_id = self.snapshot().user_id.unwrap_or_default();
            let res = self
                .http()
                .get(self.url_with_user(&user_id, "/Items"))
                .header(
                    AUTHORIZATION,
                    self.snapshot().auth_header_value().parse::<HeaderValue>()?,
                )
                .query(&[
                    ("ParentId", series_id),
                    ("IncludeItemTypes", "Episode"),
                    ("Recursive", "true"),
                    ("SortBy", "ParentIndexNumber,IndexNumber"),
                    ("SortOrder", "Ascending"),
                    ("Fields", FIELD_DETAIL),
                ])
                .send()
                .await
                .context("fetching series episodes")?;
            let result = res
                .error_for_status()
                .context("fetching series episodes")?
                .json::<QueryResult<BaseItemDto>>()
                .await
                .context("parsing series episodes")?;
            return Ok(result.items.unwrap_or_default());
        }
        self.episodes_with_fields(series_id, season_id, FIELD_DETAIL)
            .await
    }

    async fn episodes_with_fields(
        &self,
        series_id: &str,
        season_id: Option<&str>,
        fields: &str,
    ) -> Result<Vec<BaseItemDto>> {
        let session = self.snapshot();
        let mut query: Vec<(&str, String)> = vec![
            ("fields", fields.to_string()),
            ("EnableUserData", "true".to_string()),
        ];
        if let Some(id) = session.user_id.as_ref().filter(|id| !id.is_empty()) {
            query.push(("UserId", id.clone()));
        }
        if let Some(s) = season_id {
            query.push(("seasonId", s.to_string()));
        }
        let res = self
            .http()
            .get(session.url(&format!("/Shows/{series_id}/Episodes")))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&query)
            .send()
            .await
            .context("fetching episodes")?;
        let r = res
            .error_for_status()
            .context("fetching episodes")?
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
        let mut body = serde_json::json!({
            "UserId": self.snapshot().user_id.unwrap_or_default(),
            "IsPlayback": true,
            "AutoOpenLiveStream": true,
            "DeviceProfile": {
                "MaxStreamingBitrate": 120000000,
                "MaxStaticBitrate": 120000000,
                "MusicStreamingTranscodingBitrate": 192000,
                "DirectPlayProfiles": [{"Type": "Video"}],
                "TranscodingProfiles": [
                    {"Type": "Video", "Container": "mkv", "VideoCodec": "h264"},
                    {"Type": "Video", "Container": "ts", "VideoCodec": "h264", "AudioCodec": "aac,mp3,ac3"}
                ],
                "ContainerProfiles": [],
                "CodecProfiles": [],
                "ResponseProfiles": [],
                "SubtitleProfiles": [
                    {"Format": "srt", "Method": "Embed"},
                    {"Format": "srt", "Method": "External"},
                    {"Format": "ass", "Method": "Embed"},
                    {"Format": "ass", "Method": "External"},
                    {"Format": "ssa", "Method": "Embed"},
                    {"Format": "ssa", "Method": "External"},
                    {"Format": "sub", "Method": "Embed"},
                    {"Format": "sub", "Method": "External"},
                    {"Format": "smi", "Method": "Embed"},
                    {"Format": "smi", "Method": "External"},
                    {"Format": "vtt", "Method": "Embed"},
                    {"Format": "vtt", "Method": "External"},
                    {"Format": "mov_text", "Method": "Embed"},
                    {"Format": "pgssub", "Method": "Embed"},
                    {"Format": "pgs", "Method": "Embed"},
                    {"Format": "dvdsub", "Method": "Embed"},
                    {"Format": "dvbsub", "Method": "Embed"}
                ]
            }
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
        let res = self
            .http()
            .post(
                self.snapshot()
                    .url(&format!("/Items/{item_id}/PlaybackInfo")),
            )
            .header(
                AUTHORIZATION,
                self.snapshot().auth_header_value().parse::<HeaderValue>()?,
            )
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&body)
            .send()
            .await
            .context("requesting playback info")?;
        let r = res
            .error_for_status()
            .context("requesting playback info")?
            .json::<PlaybackInfo>()
            .await
            .context("parsing playback info")?;
        Ok(r)
    }

    // -- Playback reporting ---------------------------------------------

    pub async fn report_playing(&self, payload: serde_json::Value) -> Result<()> {
        self.post_json("/Sessions/Playing", payload).await
    }

    pub async fn report_progress(&self, payload: serde_json::Value) -> Result<()> {
        self.post_json("/Sessions/Playing/Progress", payload).await
    }

    pub async fn report_stopped(&self, payload: serde_json::Value) -> Result<()> {
        self.post_json("/Sessions/Playing/Stopped", payload).await
    }

    async fn post_json(&self, path: &str, payload: serde_json::Value) -> Result<()> {
        let res = self
            .http()
            .post(self.snapshot().url(path))
            .header(
                AUTHORIZATION,
                self.snapshot().auth_header_value().parse::<HeaderValue>()?,
            )
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("posting {path}"))?;
        let _ = res
            .error_for_status()
            .with_context(|| format!("posting {path}"))?;
        Ok(())
    }

    pub async fn mark_watched(&self, item_id: &str, watched: bool) -> Result<()> {
        let (session, generation) = self.snapshot_with_generation();
        let user_id = session.user_id.clone().unwrap_or_default();
        let path = format!("/Users/{user_id}/PlayedItems/{item_id}");
        let res = match watched {
            true => self
                .http()
                .post(session.url(&path))
                .header(
                    AUTHORIZATION,
                    session.auth_header_value().parse::<HeaderValue>()?,
                )
                .send()
                .await
                .context("marking watched")?,
            false => self
                .http()
                .delete(session.url(&path))
                .header(
                    AUTHORIZATION,
                    session.auth_header_value().parse::<HeaderValue>()?,
                )
                .send()
                .await
                .context("marking unwatched")?,
        };
        let _ = res.error_for_status().context("marking watched")?;
        self.emit_content_changed_if_current(generation);
        Ok(())
    }

    // -- Images ---------------------------------------------------------

    /// Fetch image bytes for an item image type.
    pub async fn image_bytes(
        &self,
        item_id: &str,
        kind: &str,
        tag: Option<&str>,
        max_width: u32,
    ) -> Result<Vec<u8>> {
        let (session, generation) = self.snapshot_with_generation();
        self.image_bytes_with(&session, generation, item_id, kind, tag, max_width).await
    }

    pub(crate) async fn image_bytes_with(
        &self, session: &Session, generation: u64, item_id: &str,
        kind: &str, tag: Option<&str>, max_width: u32,
    ) -> Result<Vec<u8>> {
        let mut query: Vec<(&str, String)> = vec![("maxWidth", max_width.to_string())];
        if let Some(t) = tag {
            query.push(("tag", t.to_string()));
        }
        let res = self
            .http()
            .get(session.url(&format!("/Items/{item_id}/Images/{kind}")))
            .header(
                AUTHORIZATION,
                session.auth_header_value().parse::<HeaderValue>()?,
            )
            .query(&query)
            .send()
            .await
            .context("fetching image")?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.emit_auth_failed_if_current(generation);
        }
        let bytes = res
            .error_for_status()
            .context("fetching image")?
            .bytes()
            .await?;
        Ok(bytes.to_vec())
    }

    /// Fetch raw bytes from an arbitrary endpoint (used for trickplay tiles).
    pub async fn get_bytes(&self, path: &str) -> Result<Vec<u8>> {
        let res = self
            .http()
            .get(self.snapshot().url(path))
            .header(
                AUTHORIZATION,
                self.snapshot().auth_header_value().parse::<HeaderValue>()?,
            )
            .send()
            .await
            .context("fetching bytes")?;
        let bytes = res
            .error_for_status()
            .context("fetching bytes")?
            .bytes()
            .await?;
        Ok(bytes.to_vec())
    }

    fn url_with_user(&self, user_id: &str, tail: &str) -> String {
        self.snapshot().url(&format!("/Users/{user_id}{tail}"))
    }
}

fn hash_items(hasher: &mut DefaultHasher, items: &[BaseItemDto]) {
    items.len().hash(hasher);
    for item in items {
        item.id.hash(hasher);
        item.name.hash(hasher);
        item.etag.hash(hasher);
        item.date_last_saved.hash(hasher);
        item.collection_type.hash(hasher);
        item.child_count.hash(hasher);
        item.user_data
            .as_ref()
            .and_then(|data| data.played)
            .hash(hasher);
        item.user_data
            .as_ref()
            .and_then(|data| data.playback_position_ticks)
            .hash(hasher);
        item.user_data
            .as_ref()
            .and_then(|data| data.play_count)
            .hash(hasher);
    }
}

fn websocket_message_changes_content(message: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(message) else {
        return false;
    };
    matches!(
        value.get("MessageType").and_then(|kind| kind.as_str()),
        Some("UserDataChanged" | "LibraryChanged" | "ItemAdded" | "ItemRemoved" | "ItemUpdated")
    )
}

#[cfg(test)]
mod websocket_contract_tests {
    use super::{websocket_message_changes_content, Api, ApiEvent, Client};
    use futures::SinkExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            handshake::server::{Request, Response},
            Message,
        },
    };

    #[test]
    fn refreshes_only_for_content_events() {
        assert!(websocket_message_changes_content(
            r#"{"MessageType":"UserDataChanged","Data":{}}"#
        ));
        assert!(websocket_message_changes_content(
            r#"{"MessageType":"LibraryChanged","Data":{}}"#
        ));
        assert!(!websocket_message_changes_content(
            r#"{"MessageType":"ForceKeepAlive","Data":{}}"#
        ));
        assert!(!websocket_message_changes_content("not JSON"));
    }

    #[tokio::test]
    async fn websocket_sends_credentials_in_header_and_refreshes_content() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let callback = |request: &Request, response: Response| {
                assert_eq!(request.uri().path(), "/socket");
                assert!(request.uri().query().is_none());
                let authorization = request.headers().get("authorization").unwrap();
                assert!(authorization
                    .to_str()
                    .unwrap()
                    .contains("Token=\"fixture-token\""));
                Ok(response)
            };
            let mut socket = accept_hdr_async(stream, callback).await.unwrap();
            socket
                .send(Message::Text(
                    r#"{"MessageType":"UserDataChanged","Data":{}}"#.into(),
                ))
                .await
                .unwrap();
            socket.close(None).await.unwrap();
        });
        let (api, mut events) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("fixture-token".into());
        api.set_session(session.clone());

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            api.websocket_once(session, api.generation()),
        )
        .await
        .expect("WebSocket test timed out")
        .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(ApiEvent::WebSocketConnected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(ApiEvent::ContentChanged)
        ));
        server.await.unwrap();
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
            | "token"
            | "x-emby-token"
            | "x-mediabrowser-token"
    )
}

/// Validate that a base URL points at a reachable Jellyfin server.
pub async fn check_public_info(base_url: &str) -> Result<PublicInfo> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("building check client")?;
    let res = client
        .get(format!(
            "{}/System/Info/Public",
            base_url.trim_end_matches('/')
        ))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("contacting server")?;
    let info: PublicInfo = res.json().await.context("parsing server info")?;
    Ok(info)
}

/// Discover Jellyfin servers on the local network via UDP broadcast.
pub mod discovery {
    use std::net::UdpSocket;
    use std::time::Duration;

    use super::*;

    pub fn discover(timeout_secs: u64) -> Vec<DiscoveredServer> {
        let mut found = Vec::new();
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            return found;
        };
        let _ = sock.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
        let _ = sock.set_broadcast(true);
        if sock
            .send_to(b"who is JellyfinServer?", ("255.255.255.255", 7359))
            .is_err()
        {
            return found;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
        let mut buf = [0u8; 4096];
        while std::time::Instant::now() < deadline {
            match sock.recv_from(&mut buf) {
                Ok((len, _)) => {
                    if let Ok(text) = std::str::from_utf8(&buf[..len]) {
                        if let Ok(server) = parse_discovery_response(text) {
                            found.push(server);
                        }
                    }
                }
                Err(_) => break,
            }
        }
        found
    }

    fn parse_discovery_response(text: &str) -> Result<DiscoveredServer> {
        let server: DiscoveredServer =
            serde_json::from_str(text).context("parsing Jellyfin discovery response")?;
        if server.address.is_some() || server.endpoint_address.is_some() {
            Ok(server)
        } else {
            bail!("not a Jellyfin discovery response")
        }
    }

    #[cfg(test)]
    mod tests {
        use super::parse_discovery_response;

        #[test]
        fn parses_json_discovery_response() {
            let server = parse_discovery_response(
                r#"{"Id":"server","Name":"Jellyfin","Address":"http://host:8096"}"#,
            )
            .unwrap();

            assert_eq!(server.id.as_deref(), Some("server"));
            assert_eq!(server.address.as_deref(), Some("http://host:8096"));
        }

        #[test]
        fn rejects_non_discovery_json() {
            assert!(parse_discovery_response(r#"{"Name":"Jellyfin"}"#).is_err());
        }
    }
}
