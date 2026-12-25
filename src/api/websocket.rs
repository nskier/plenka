use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

use super::models::UserDataDto;
use super::{Api, Session};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisconnectKind {
    BeforeConnect,
    AfterConnect,
}

enum WsOutcome {
    ChannelClosed,
    SessionChanged,
    Disconnected(DisconnectKind),
}

enum ParsedWsMessage {
    ContentChanged,
    UserDataChanged {
        user_id: Option<String>,
        updates: Vec<(String, UserDataDto)>,
    },
    LibraryChanged {
        removed: Vec<String>,
        has_delta: bool,
    },
    ForceKeepAlive(Duration),
    KeepAlive,
    Other,
}

impl Api {
    /// Keep a single socket for the active session. Credentials are sent in
    /// the HTTP Upgrade header and never added to the WebSocket URL.
    pub async fn websocket_sync_loop(&self) {
        let mut gen_rx = self.subscribe_generation();
        let mut backoff = INITIAL_BACKOFF;
        let mut reconnect_refresh_gen: Option<u64> = None;

        loop {
            if self.events_is_closed() {
                return;
            }
            let (session, generation) = self.snapshot_with_generation();
            let _ = gen_rx.borrow_and_update();

            if !session.is_authenticated() {
                backoff = INITIAL_BACKOFF;
                reconnect_refresh_gen = None;
                tokio::select! {
                    _ = self.events_closed() => return,
                    res = gen_rx.changed() => {
                        if res.is_err() {
                            return;
                        }
                        continue;
                    }
                }
            }

            if reconnect_refresh_gen != Some(generation) {
                backoff = INITIAL_BACKOFF;
            }
            let refresh_on_connect = reconnect_refresh_gen == Some(generation);

            match self
                .run_websocket_session(session, generation, refresh_on_connect, &mut gen_rx)
                .await
            {
                WsOutcome::ChannelClosed => return,
                WsOutcome::SessionChanged => {
                    backoff = INITIAL_BACKOFF;
                    reconnect_refresh_gen = None;
                }
                WsOutcome::Disconnected(kind) => {
                    if kind == DisconnectKind::AfterConnect {
                        backoff = INITIAL_BACKOFF;
                        reconnect_refresh_gen = Some(generation);
                    }
                    let wait = jittered_backoff(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    tokio::select! {
                        _ = self.events_closed() => return,
                        res = gen_rx.changed() => {
                            if res.is_err() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
    }

    async fn run_websocket_session(
        &self,
        session: Session,
        generation: u64,
        refresh_on_connect: bool,
        gen_rx: &mut watch::Receiver<u64>,
    ) -> WsOutcome {
        let request = match build_websocket_request(&session) {
            Ok(req) => req,
            Err(_) => return WsOutcome::Disconnected(DisconnectKind::BeforeConnect),
        };

        let is_tls = request.uri().scheme_str() == Some("wss");
        let connect_fut = async move {
            let connector = if is_tls {
                Some(tokio_tungstenite::Connector::Rustls(
                    super::shared_tls_config_async().await,
                ))
            } else {
                Some(tokio_tungstenite::Connector::Plain)
            };
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, connector).await
        };
        tokio::pin!(connect_fut);
        let connect_timeout = tokio::time::sleep(CONNECT_TIMEOUT);
        tokio::pin!(connect_timeout);

        let mut socket = tokio::select! {
            _ = self.events_closed() => return WsOutcome::ChannelClosed,
            res = gen_rx.changed() => {
                return if res.is_err() {
                    WsOutcome::ChannelClosed
                } else {
                    WsOutcome::SessionChanged
                };
            }
            _ = &mut connect_timeout => {
                return WsOutcome::Disconnected(DisconnectKind::BeforeConnect);
            }
            res = &mut connect_fut => match res {
                Ok((socket, _)) => socket,
                Err(_) => return WsOutcome::Disconnected(DisconnectKind::BeforeConnect),
            }
        };

        if self.generation() != generation {
            let _ = socket.close(None).await;
            return WsOutcome::SessionChanged;
        }

        self.emit_websocket_connected_if_current(generation);
        if refresh_on_connect {
            self.emit_content_changed_if_current(generation);
        }

        let mut keepalive_interval: Option<Duration> = None;
        let mut next_keepalive: Option<Instant> = None;

        loop {
            let keepalive_sleep = async {
                match next_keepalive {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                _ = self.events_closed() => {
                    let _ = socket.close(None).await;
                    return WsOutcome::ChannelClosed;
                }
                res = gen_rx.changed() => {
                    let _ = socket.close(None).await;
                    return if res.is_err() {
                        WsOutcome::ChannelClosed
                    } else {
                        WsOutcome::SessionChanged
                    };
                }
                _ = keepalive_sleep, if next_keepalive.is_some() => {
                    if socket
                        .send(Message::Text(r#"{"MessageType":"KeepAlive"}"#.into()))
                        .await
                        .is_err()
                    {
                        return WsOutcome::Disconnected(DisconnectKind::AfterConnect);
                    }
                    if let Some(interval) = keepalive_interval {
                        next_keepalive = Some(Instant::now() + interval);
                    }
                }
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        match parse_websocket_message(&text) {
                            ParsedWsMessage::ContentChanged => {
                                self.emit_content_changed_if_current(generation);
                            }
                            ParsedWsMessage::UserDataChanged { user_id, updates } => {
                                self.emit_user_data_changed_if_current(
                                    generation, user_id, updates,
                                );
                            }
                            ParsedWsMessage::LibraryChanged { removed, has_delta } => {
                                self.emit_library_changed_if_current(
                                    generation, removed, has_delta,
                                );
                            }
                            ParsedWsMessage::ForceKeepAlive(interval) => {
                                keepalive_interval = Some(interval);
                                next_keepalive = Some(Instant::now() + interval);
                                if socket
                                    .send(Message::Text(r#"{"MessageType":"KeepAlive"}"#.into()))
                                    .await
                                    .is_err()
                                {
                                    return WsOutcome::Disconnected(DisconnectKind::AfterConnect);
                                }
                            }
                            ParsedWsMessage::KeepAlive | ParsedWsMessage::Other => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            return WsOutcome::Disconnected(DisconnectKind::AfterConnect);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return WsOutcome::Disconnected(DisconnectKind::AfterConnect);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => {
                        return WsOutcome::Disconnected(DisconnectKind::AfterConnect);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn websocket_once(&self, session: Session, generation: u64) -> Result<()> {
        let mut gen_rx = self.subscribe_generation();
        let _ = gen_rx.borrow_and_update();
        match self
            .run_websocket_session(session, generation, false, &mut gen_rx)
            .await
        {
            WsOutcome::ChannelClosed | WsOutcome::SessionChanged => Ok(()),
            WsOutcome::Disconnected(DisconnectKind::AfterConnect) => Ok(()),
            WsOutcome::Disconnected(DisconnectKind::BeforeConnect) => {
                bail!("failed to connect Jellyfin WebSocket")
            }
        }
    }
}

fn build_websocket_request(
    session: &Session,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
    let mut url = reqwest::Url::parse(&session.url("/socket"))
        .context("active Jellyfin server URL is invalid")?;
    match url.scheme() {
        "http" => url.set_scheme("ws").expect("valid WebSocket scheme"),
        "https" => url.set_scheme("wss").expect("valid WebSocket scheme"),
        _ => bail!("Jellyfin server URL must use HTTP or HTTPS"),
    }
    url.set_query(None);
    url.set_fragment(None);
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
    Ok(request)
}

fn json_string_array(val: Option<&serde_json::Value>) -> Option<Vec<String>> {
    val?.as_array().map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string))
            .collect()
    })
}

fn parse_websocket_message(message: &str) -> ParsedWsMessage {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(message) else {
        return ParsedWsMessage::Other;
    };
    let data = value.get("Data");
    match value.get("MessageType").and_then(|kind| kind.as_str()) {
        Some("UserDataChanged") => {
            let user_id = data
                .and_then(|d| d.get("UserId"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let updates: Vec<(String, UserDataDto)> = data
                .and_then(|d| d.get("UserDataList"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|entry| {
                            let id = entry
                                .get("ItemId")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())?
                                .to_string();
                            let ud = serde_json::from_value::<UserDataDto>(entry.clone()).ok()?;
                            Some((id, ud))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if updates.is_empty() {
                ParsedWsMessage::ContentChanged
            } else {
                ParsedWsMessage::UserDataChanged { user_id, updates }
            }
        }
        Some("LibraryChanged") => {
            let added = json_string_array(data.and_then(|d| d.get("ItemsAdded")));
            let updated = json_string_array(data.and_then(|d| d.get("ItemsUpdated")));
            let removed = json_string_array(data.and_then(|d| d.get("ItemsRemoved")));
            if added.is_none() && updated.is_none() && removed.is_none() {
                ParsedWsMessage::ContentChanged
            } else {
                let removed = removed.unwrap_or_default();
                let has_delta =
                    added.is_some_and(|v| !v.is_empty()) || updated.is_some_and(|v| !v.is_empty());
                if removed.is_empty() && !has_delta {
                    ParsedWsMessage::Other
                } else {
                    ParsedWsMessage::LibraryChanged { removed, has_delta }
                }
            }
        }
        Some("ItemRemoved") => {
            let id = data
                .and_then(|d| d.as_str().or_else(|| d.get("Id").and_then(|v| v.as_str())))
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            match id {
                Some(id) => ParsedWsMessage::LibraryChanged {
                    removed: vec![id],
                    has_delta: false,
                },
                None => ParsedWsMessage::ContentChanged,
            }
        }
        Some("ItemAdded" | "ItemUpdated") => ParsedWsMessage::LibraryChanged {
            removed: Vec::new(),
            has_delta: true,
        },
        Some("ForceKeepAlive") => {
            let secs = value
                .get("Data")
                .and_then(|d| d.as_u64())
                .unwrap_or(30)
                .clamp(10, 300);
            ParsedWsMessage::ForceKeepAlive(Duration::from_secs((secs / 2).max(5)))
        }
        Some("KeepAlive") => ParsedWsMessage::KeepAlive,
        _ => ParsedWsMessage::Other,
    }
}

fn jittered_backoff(base: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    let mixed = nanos.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(23) ^ 0xbf58_476d_1ce4_e5b9;
    let factor_millis = 750 + (mixed % 500);
    let ms = (base.as_millis() as u64).saturating_mul(factor_millis) / 1000;
    Duration::from_millis(ms.max(100))
}

#[cfg(test)]
mod websocket_contract_tests {
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            handshake::server::{Request, Response},
            Message,
        },
    };

    use super::{parse_websocket_message, ParsedWsMessage};
    use crate::api::{Api, ApiEvent, Client};

    fn websocket_message_changes_content(message: &str) -> bool {
        matches!(
            parse_websocket_message(message),
            ParsedWsMessage::ContentChanged
                | ParsedWsMessage::UserDataChanged { .. }
                | ParsedWsMessage::LibraryChanged { .. }
        )
    }

    #[test]
    fn refreshes_only_for_content_events() {
        assert!(websocket_message_changes_content(
            r#"{"MessageType":"UserDataChanged","Data":{}}"#
        ));
        assert!(matches!(
            parse_websocket_message(
                r#"{"MessageType":"UserDataChanged","Data":{"UserId":"u1","UserDataList":[{"ItemId":"m1","Played":true}]}}"#
            ),
            ParsedWsMessage::UserDataChanged { ref user_id, ref updates }
                if user_id.as_deref() == Some("u1") && updates.len() == 1 && updates[0].0 == "m1" && updates[0].1.played == Some(true)
        ));
        assert!(websocket_message_changes_content(
            r#"{"MessageType":"LibraryChanged","Data":{}}"#
        ));
        assert!(matches!(
            parse_websocket_message(
                r#"{"MessageType":"LibraryChanged","Data":{"ItemsAdded":[],"ItemsUpdated":[],"ItemsRemoved":["m1"]}}"#
            ),
            ParsedWsMessage::LibraryChanged { ref removed, has_delta: false }
                if removed == &["m1"]
        ));
        assert!(!websocket_message_changes_content(
            r#"{"MessageType":"ForceKeepAlive","Data":30}"#
        ));
        assert!(!websocket_message_changes_content(
            r#"{"MessageType":"KeepAlive"}"#
        ));
        assert!(!websocket_message_changes_content("not JSON"));
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn websocket_sends_credentials_in_header_and_replies_to_force_keep_alive() {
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
                    r#"{"MessageType":"ForceKeepAlive","Data":30}"#.into(),
                ))
                .await
                .unwrap();
            let reply = socket.next().await.unwrap().unwrap();
            assert_eq!(
                reply,
                Message::Text(r#"{"MessageType":"KeepAlive"}"#.into())
            );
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
            Duration::from_secs(5),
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
            Some(ApiEvent::ContentChanged { .. })
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn websocket_sync_loop_switches_session_immediately_and_refreshes_only_after_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (first_connected_tx, first_connected_rx) = oneshot::channel();
        let (second_connected_tx, second_connected_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            // Connection 1: user-a connects, then connection stays open until client switches session.
            let (stream1, _) = listener.accept().await.unwrap();
            let cb1 = |request: &Request, response: Response| {
                let auth = request
                    .headers()
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert!(auth.contains("Token=\"token-a\""));
                Ok(response)
            };
            let mut ws1 = accept_hdr_async(stream1, cb1).await.unwrap();
            first_connected_tx.send(()).unwrap();
            // Wait for close caused by session switch.
            while let Some(Ok(msg)) = ws1.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }

            // Connection 2: user-b connects immediately after set_session, then server drops it.
            let (stream2, _) = listener.accept().await.unwrap();
            let cb2 = |request: &Request, response: Response| {
                let auth = request
                    .headers()
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert!(auth.contains("Token=\"token-b\""));
                Ok(response)
            };
            let mut ws2 = accept_hdr_async(stream2, cb2).await.unwrap();
            second_connected_tx.send(()).unwrap();
            ws2.close(None).await.unwrap();

            // Connection 3: user-b reconnects after drop -> should emit WebSocketConnected then ContentChanged.
            let (stream3, _) = listener.accept().await.unwrap();
            let cb3 = |request: &Request, response: Response| {
                let auth = request
                    .headers()
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert!(auth.contains("Token=\"token-b\""));
                Ok(response)
            };
            let mut ws3 = accept_hdr_async(stream3, cb3).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            ws3.close(None).await.unwrap();
        });

        let (api, mut events) = Api::new(Client::new(&base, "device".into()));
        let loop_api = api.clone();
        let loop_task = tokio::spawn(async move {
            loop_api.websocket_sync_loop().await;
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            // Unauthenticated -> authenticated for user-a should connect without waiting 1s.
            let mut session_a = api.snapshot();
            session_a.user_id = Some("user-a".into());
            session_a.token = Some("token-a".into());
            api.set_session(session_a);

            first_connected_rx.await.unwrap();
            assert!(matches!(
                events.recv().await,
                Some(ApiEvent::WebSocketConnected)
            ));

            // Switching to user-b must immediately reconnect (no 5s wait).
            let mut session_b = api.snapshot();
            session_b.user_id = Some("user-b".into());
            session_b.token = Some("token-b".into());
            api.set_session(session_b);

            second_connected_rx.await.unwrap();
            assert!(matches!(
                events.recv().await,
                Some(ApiEvent::WebSocketConnected)
            ));

            // After connection 2 drops, ContentChanged must NOT fire before reconnect!
            // It should fire AFTER connection 3 emits WebSocketConnected.
            assert!(matches!(
                events.recv().await,
                Some(ApiEvent::WebSocketConnected)
            ));
            assert!(matches!(
                events.recv().await,
                Some(ApiEvent::ContentChanged { .. })
            ));

            // Dropping events receiver stops websocket_sync_loop cleanly.
            drop(events);
            loop_task.await.unwrap();
            server.await.unwrap();
        })
        .await
        .expect("websocket sync loop test timed out");
    }
}
