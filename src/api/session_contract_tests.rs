use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) target: String,
    headers: Vec<(String, String)>,
    pub(crate) body: String,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub(crate) async fn read_request<S: tokio::io::AsyncRead + Unpin>(socket: &mut S) -> Request {
    let mut request = Vec::new();
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        request.push(socket.read_u8().await.unwrap());
        assert!(request.len() < 32 * 1024);
    }
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap()
        + 4;
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length").then_some(value)
        })
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    request.resize(header_end + content_length, 0);
    socket.read_exact(&mut request[header_end..]).await.unwrap();
    let head = String::from_utf8(request[..header_end].to_vec()).unwrap();
    let mut lines = head.lines();
    let mut request_line = lines.next().unwrap().split_whitespace();
    let method = request_line.next().unwrap().to_string();
    let target = request_line.next().unwrap().to_string();
    let headers = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_string(), value.trim().to_string()))
        })
        .collect();
    Request {
        method,
        target,
        headers,
        body: String::from_utf8(request[header_end..].to_vec()).unwrap(),
    }
}

pub(crate) async fn respond<S: tokio::io::AsyncWrite + Unpin>(socket: &mut S, body: &str) {
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn respond_encoded(socket: &mut tokio::net::TcpStream, encoding: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
}

#[tokio::test]
async fn authenticate_sends_jellyfin_body_and_header_without_token_in_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/Users/AuthenticateByName");
        let authorization = request.header("authorization").unwrap();
        assert!(authorization.starts_with("MediaBrowser "));
        assert!(authorization.contains("DeviceId=\"device\""));
        assert!(authorization.contains("Token=\"\""));
        assert!(!request.target.contains("secret-password"));
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["username"], "alice");
        assert_eq!(body["Pw"], "secret-password");
        respond(
            &mut socket,
            r#"{"AccessToken":"fixture-token","User":{"Id":"user-a"},"ServerId":"server-a"}"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let session = api.snapshot();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        api.authenticate_with(&session, "alice", "secret-password"),
    )
    .await
    .expect("authentication request timed out")
    .unwrap();
    assert_eq!(result.access_token.as_deref(), Some("fixture-token"));
    assert_eq!(result.user.unwrap().id.as_deref(), Some("user-a"));
    server.await.unwrap();
}

#[tokio::test]
async fn quick_connect_uses_candidate_server_and_exchanges_secret_for_validated_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (method, target, response) in [
            ("GET", "/QuickConnect/Enabled", "true"),
            (
                "POST",
                "/QuickConnect/Initiate",
                r#"{"Authenticated":false,"Secret":"one-time-secret","Code":"123456"}"#,
            ),
            (
                "GET",
                "/QuickConnect/Connect?secret=one-time-secret",
                r#"{"Authenticated":true}"#,
            ),
            (
                "POST",
                "/Users/AuthenticateWithQuickConnect",
                r#"{"AccessToken":"fixture-token","User":{"Id":"user-a","Name":"alice"},"ServerId":"server-a"}"#,
            ),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            assert_eq!(request.method, method);
            assert_eq!(request.target, target);
            assert!(request
                .header("authorization")
                .unwrap()
                .contains("DeviceId=\"device\""));
            assert!(request
                .header("authorization")
                .unwrap()
                .contains("Token=\"\""));
            assert!(!request.target.contains("fixture-token"));
            if target == "/Users/AuthenticateWithQuickConnect" {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&request.body).unwrap()["Secret"],
                    "one-time-secret"
                );
            }
            respond(&mut socket, response).await;
        }
    });
    let (api, _) = Api::new(Client::new("https://other-server.test", "device".into()));
    let mut candidate = api.snapshot();
    candidate.base_url = base.clone();
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(api.quick_connect_enabled(&candidate).await.unwrap());
        let initiation = api.quick_connect_initiate(&candidate).await.unwrap();
        assert_eq!(initiation.code.as_deref(), Some("123456"));
        let secret = initiation.secret.unwrap();
        assert!(
            api.quick_connect_status(&candidate, &secret)
                .await
                .unwrap()
                .authenticated
        );
        let result = api
            .authenticate_quick_connect(&candidate, &secret)
            .await
            .unwrap();
        let (session, username) = candidate.authenticated(result, None).unwrap();
        assert_eq!(session.base_url, base);
        assert_eq!(session.user_id.as_deref(), Some("user-a"));
        assert_eq!(session.token.as_deref(), Some("fixture-token"));
        assert_eq!(username, "alice");
        assert_eq!(api.snapshot().base_url, "https://other-server.test");
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn authentication_rejects_empty_tokens_and_user_ids() {
    for body in [
        r#"{"AccessToken":"","User":{"Id":"id","Name":"alice"}}"#,
        r#"{"AccessToken":"token","User":{"Id":"","Name":"alice"}}"#,
    ] {
        let candidate = Client::new("https://server.test", "device".into()).session;
        assert!(candidate
            .authenticated(serde_json::from_str(body).unwrap(), None)
            .is_err());
    }
}

#[tokio::test]
async fn quick_connect_status_errors_do_not_expose_the_secret() {
    use tokio::io::AsyncWriteExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert!(request.target.contains("fixture-secret"));
        socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        api.quick_connect_status(&api.snapshot(), "fixture-secret"),
    )
    .await
    .unwrap()
    .expect_err("status request should fail");
    assert!(!format!("{error:#}").contains("fixture-secret"));
    assert!(!format!("{error:?}").contains("fixture-secret"));
    server.await.unwrap();
}

#[tokio::test]
async fn season_and_episode_lists_include_watched_data_for_the_active_user() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (path, key, val) in [
            ("/Shows/series-a/Seasons", "fields", FIELD_SEASON),
            ("/Shows/series-a/Episodes", "fields", FIELD_EPISODE),
            ("/Shows/NextUp", "SeriesId", "series-a"),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
            assert_eq!(url.path(), path);
            let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(query.get("UserId").map(String::as_str), Some("user-a"));
            assert_eq!(
                query.get("EnableUserData").map(String::as_str),
                Some("true")
            );
            assert_eq!(query.get(key).map(String::as_str), Some(val));
            assert_eq!(query["ImageTypeLimit"], "1");
            if path == "/Shows/NextUp" {
                assert_eq!(query.get("Limit").map(String::as_str), Some("1"));
                assert_eq!(query.get("Fields").map(String::as_str), Some(FIELD_EPISODE));
            } else {
                assert_eq!(
                    query["EnableImageTypes"],
                    if path.ends_with("/Seasons") {
                        "Primary"
                    } else {
                        "Primary,Thumb"
                    }
                );
            }
            assert!(request
                .header("authorization")
                .unwrap()
                .contains("Token=\"fixture-token\""));
            respond(
                &mut socket,
                r#"{"Items":[{"Id":"item-a","SeasonId":"season-2","UserData":{"Played":true,"UnplayedItemCount":0}}]}"#,
            )
            .await;
        }
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session);
    tokio::time::timeout(Duration::from_secs(5), async {
        assert_eq!(
            api.seasons("series-a").await.unwrap()[0]
                .user_data
                .as_ref()
                .unwrap()
                .played,
            Some(true)
        );
        assert_eq!(
            api.episodes("series-a", None).await.unwrap()[0]
                .user_data
                .as_ref()
                .unwrap()
                .played,
            Some(true)
        );
        assert_eq!(
            api.next_up_for_series("series-a", 1).await.unwrap()[0]
                .season_id
                .as_deref(),
            Some("season-2")
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn sidebar_and_home_requests_use_authenticated_user_and_library_scope() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        assert_eq!(request.method, "GET");
        let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/Users/user-a/Views");
        assert_eq!(query["ImageTypeLimit"], "1");
        assert_eq!(query["EnableImageTypes"], "Primary");
        respond(
            &mut socket,
            r#"{"Items":[{"Id":"library-a","Name":"Movies","Type":"CollectionFolder"}]}"#,
        )
        .await;

        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(url.path(), "/Users/user-a/Items");
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("ParentId"), Some(&"library-a".to_string()));
        assert_eq!(
            query.get("IncludeItemTypes"),
            Some(&"Movie,Series".to_string())
        );
        assert_eq!(query.get("Recursive"), Some(&"true".to_string()));
        assert_eq!(query["EnableTotalRecordCount"], "false");
        assert_eq!(query["ImageTypeLimit"], "1");
        assert_eq!(query["EnableImageTypes"], "Primary,Thumb");
        respond(&mut socket, r#"{"Items":[]}"#).await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session);

    let views = tokio::time::timeout(Duration::from_secs(5), api.views())
        .await
        .expect("views request timed out")
        .unwrap();
    assert_eq!(views[0].id.as_deref(), Some("library-a"));
    let items = tokio::time::timeout(
        Duration::from_secs(5),
        api.items(
            Some("library-a"),
            &["Movie", "Series"],
            true,
            None,
            None,
            None,
            None,
            None,
        ),
    )
    .await
    .expect("library request timed out")
    .unwrap();
    assert!(items.is_empty());
    server.await.unwrap();
}

#[tokio::test]
async fn continue_watching_request_has_resume_filter_and_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(url.path(), "/Users/user-a/Items/Resume");
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["MediaTypes"], "Video");
        assert_eq!(query["Limit"], "15");
        assert_eq!(query["EnableTotalRecordCount"], "false");
        assert_eq!(query["ImageTypeLimit"], "1");
        assert_eq!(query["EnableImageTypes"], "Primary,Thumb,Backdrop,Logo");
        respond(
            &mut socket,
            r#"{"Items":[{"Id":"episode-a","Type":"Episode"}]}"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    api.set_session(session);
    let items = tokio::time::timeout(Duration::from_secs(5), api.continue_watching(15))
        .await
        .expect("continue watching request timed out")
        .unwrap();
    assert_eq!(items[0].id.as_deref(), Some("episode-a"));
    server.await.unwrap();
}

#[tokio::test]
async fn latest_library_request_is_scoped_to_library_and_item_types() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(url.path(), "/Users/user-a/Items/Latest");
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("ParentId"), Some(&"library-a".to_string()));
        assert_eq!(query.get("IncludeItemTypes"), Some(&"Movie".to_string()));
        assert_eq!(query.get("Limit"), Some(&"12".to_string()));
        assert_eq!(query["ImageTypeLimit"], "1");
        assert_eq!(query["EnableImageTypes"], "Primary,Thumb,Backdrop,Logo");
        respond(
            &mut socket,
            r#"[{"Id":"movie-a","Name":"New Movie","Type":"Movie"}]"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    api.set_session(session);
    let items = tokio::time::timeout(
        Duration::from_secs(5),
        api.latest(Some("library-a"), 12, &["Movie"]),
    )
    .await
    .expect("latest request timed out")
    .unwrap();
    assert_eq!(items[0].id.as_deref(), Some("movie-a"));
    server.await.unwrap();
}

#[tokio::test]
async fn search_request_is_authenticated_and_video_scoped() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/Users/user-a/Items");
        assert!(request
            .header("authorization")
            .unwrap()
            .contains("Token=\"fixture-token\""));
        assert_eq!(query.get("SearchTerm"), Some(&"alien".to_string()));
        assert_eq!(query.get("Recursive"), Some(&"true".to_string()));
        assert_eq!(
            query.get("IncludeItemTypes"),
            Some(&"Movie,Series,Video,MusicVideo,BoxSet".to_string())
        );
        assert_eq!(query.get("Limit"), Some(&"200".to_string()));
        assert_eq!(query["ImageTypeLimit"], "1");
        assert_eq!(query["EnableImageTypes"], "Primary,Thumb");
        assert!(!query.contains_key("Fields"));
        respond(
            &mut socket,
            r#"{"Items":[{"Id":"movie-a","Type":"Movie"}],"TotalRecordCount":42}"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session);

    let (generation, items, total) = api.search_items("alien", 200).await.unwrap();
    assert_eq!(generation, api.generation());
    assert_eq!(items[0].id.as_deref(), Some("movie-a"));
    assert_eq!(total, 42);
    server.await.unwrap();
}

#[tokio::test]
async fn season_playlist_requests_playback_details_for_the_selected_season() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/Shows/series-a/Episodes");
        assert_eq!(query.get("seasonId"), Some(&"season-a".to_string()));
        assert_eq!(query["fields"], FIELD_PLAYBACK);
        assert_eq!(query["EnableImages"], "false");
        assert!(request
            .header("authorization")
            .unwrap()
            .contains("Token=\"fixture-token\""));
        respond(
            &mut socket,
            r#"{"Items":[{"Id":"episode-a","Type":"Episode","IndexNumber":1}]}"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session);

    let episodes = api
        .episodes_for_playback("series-a", Some("season-a"))
        .await
        .unwrap();
    assert_eq!(episodes[0].id.as_deref(), Some("episode-a"));
    server.await.unwrap();
}

#[tokio::test]
async fn whole_series_playlist_requests_all_recursive_episodes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/Users/user-a/Items");
        assert_eq!(query.get("ParentId"), Some(&"series-a".to_string()));
        assert_eq!(query.get("IncludeItemTypes"), Some(&"Episode".to_string()));
        assert_eq!(query.get("Recursive"), Some(&"true".to_string()));
        assert_eq!(query["EnableTotalRecordCount"], "false");
        assert_eq!(query["EnableImages"], "false");
        assert!(!query.contains_key("seasonId"));
        respond(
            &mut socket,
            r#"{"Items":[{"Id":"episode-a","Type":"Episode"},{"Id":"episode-b","Type":"Episode"}]}"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session);

    let episodes = api.episodes_for_playback("series-a", None).await.unwrap();
    assert_eq!(episodes.len(), 2);
    server.await.unwrap();
}

#[tokio::test]
async fn views_keep_only_video_libraries_and_collections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut socket).await;
        respond(
            &mut socket,
            r#"{"Items":[
                {"Id":"movies","Name":"Movies","Type":"CollectionFolder","CollectionType":"movies"},
                {"Id":"shows","Name":"Shows","Type":"CollectionFolder","CollectionType":"tvshows"},
                {"Id":"sets","Name":"Collections","Type":"CollectionFolder","CollectionType":"boxsets"},
                {"Id":"music","Name":"Music","Type":"CollectionFolder","CollectionType":"music"},
                {"Id":"books","Name":"Books","Type":"CollectionFolder","CollectionType":"books"},
                {"Id":"playlists","Name":"Playlists","Type":"CollectionFolder","CollectionType":"playlists"},
                {"Id":"photos","Name":"Photos","Type":"CollectionFolder","CollectionType":"photos"}
            ]}"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session);

    let views = tokio::time::timeout(Duration::from_secs(5), api.views())
        .await
        .expect("views request timed out")
        .unwrap();
    let ids: Vec<_> = views.iter().filter_map(|view| view.id.clone()).collect();
    assert_eq!(ids, vec!["movies", "shows", "sets"]);
    server.await.unwrap();
}

#[tokio::test]
async fn old_session_unauthorized_response_cannot_emit_current_session_failure() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (received_tx, received_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let byte = socket.read_u8().await.unwrap();
                request.push(byte);
                assert!(request.len() < 16384);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(request.contains("Token=\"account-a-token\""));
            assert!(!request.lines().next().unwrap().contains("account-a-token"));
            received_tx.send(()).unwrap();
            release_rx.await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let (api, mut events) = Api::new(Client::new(&base, "device".into()));
        let mut first = api.snapshot();
        first.token = Some("account-a-token".into());
        first.user_id = Some("account-a".into());
        api.set_session(first);
        let request_api = api.clone();
        let request = tokio::spawn(async move {
            request_api
                .image_bytes("item-a", "Primary", None, 100)
                .await
        });
        received_rx.await.unwrap();
        let mut second = api.snapshot();
        second.token = Some("account-b-token".into());
        second.user_id = Some("account-b".into());
        api.set_session(second);
        release_tx.send(()).unwrap();
        assert!(request.await.unwrap().is_err());
        server.await.unwrap();
        assert_eq!(api.snapshot().user_id.as_deref(), Some("account-b"));
        assert!(
            events.try_recv().is_err(),
            "stale authorization failure escaped into the active session's event stream"
        );
    })
    .await
    .expect("session race test timed out");
}

#[test]
fn sanitize_server_url_enforces_origin_subpath_traversal_fragments_and_credentials() {
    let root_session = Session {
        base_url: "https://media.example.com".into(),
        token: Some("secret-tok".into()),
        user_id: Some("user-1".into()),
        server_id: None,
        server_name: None,
        device_id: "dev-1".into(),
    };
    let subpath_session = Session {
        base_url: "https://media.example.com/jellyfin/".into(),
        ..root_session.clone()
    };

    // Subpath double-prefix prevention and clean prefixing.
    assert_eq!(
        Api::sanitize_server_url_for(
            &subpath_session,
            "/jellyfin/Videos/1/master.m3u8?ApiKey=abc&quality=high#frag"
        )
        .unwrap(),
        "https://media.example.com/jellyfin/Videos/1/master.m3u8?quality=high"
    );
    assert_eq!(
        Api::sanitize_server_url_for(
            &subpath_session,
            "/Videos/1/master.m3u8?access-token=a&x_emby_token=b&secret=c&keep=1#sec"
        )
        .unwrap(),
        "https://media.example.com/jellyfin/Videos/1/master.m3u8?keep=1"
    );
    assert_eq!(
        Api::sanitize_server_url_for(&root_session, "/Videos/1/stream?token=x&keep=2#ignored")
            .unwrap(),
        "https://media.example.com/Videos/1/stream?keep=2"
    );

    // Path traversal escaping base path or root must be rejected.
    for bad in [
        "/../other-app",
        "/jellyfin/../other-app",
        "/%2e%2e/other-app",
        "https://media.example.com/other-app",
        "https://media.example.com/jellyfin-other/Videos/1",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "ftp://media.example.com/Videos/1",
        "//evil.example.com/Videos/1",
        "https://user:pass@media.example.com/jellyfin/Videos/1",
        "",
    ] {
        assert!(
            Api::sanitize_server_url_for(&subpath_session, bad).is_err(),
            "expected rejection for {bad:?}"
        );
    }

    // Root base URL also rejects leading .. traversal.
    assert!(Api::sanitize_server_url_for(&root_session, "/../other-app").is_err());
    assert!(Api::sanitize_server_url_for(&root_session, "/%2E%2E/other-app").is_err());
}

#[tokio::test]
async fn current_session_401_emits_auth_failed_across_authenticated_endpoints() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..10 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
    });

    let (api, mut events) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session.clone());
    let expected_gen = api.generation();

    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(api.views().await.is_err());
        assert!(api.continue_watching(10).await.is_err());
        assert!(api.next_up(10).await.is_err());
        assert!(api.next_up_for_series("series-1", 1).await.is_err());
        assert!(api.seasons("series-1").await.is_err());
        assert!(api.episodes("series-1", None).await.is_err());
        assert!(api
            .playback_info("item-1", None, None, None, false)
            .await
            .is_err());
        assert!(api.mark_watched("item-1", false).await.is_err());
        assert!(api
            .report_playing_with(&session, expected_gen, json!({}))
            .await
            .is_err());
        assert!(api
            .get_bytes_with(&session, expected_gen, "/Videos/1/Trickplay/320/0.jpg")
            .await
            .is_err());
    })
    .await
    .expect("401 endpoint checks timed out");

    for _ in 0..10 {
        match events.recv().await {
            Some(ApiEvent::AuthFailed(gen)) => assert_eq!(gen, expected_gen),
            other => panic!("expected AuthFailed({expected_gen}), got {other:?}"),
        }
    }
    server.await.unwrap();
}

#[tokio::test]
async fn session_pinned_methods_use_snapshot_and_mark_unwatched_reports_correct_context() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let r1 = read_request(&mut s1).await;
        assert_eq!(r1.target, "/Sessions/Playing/Progress");
        assert!(r1
            .header("authorization")
            .unwrap()
            .contains("Token=\"tok-a\""));
        respond(&mut s1, "{}").await;

        let (mut s2, _) = listener.accept().await.unwrap();
        let r2 = read_request(&mut s2).await;
        assert_eq!(r2.method, "DELETE");
        assert_eq!(r2.target, "/Users/user-b/PlayedItems/item%2F1");
        s2.write_all(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    });

    let (api, _) = Api::new(Client::new(&base, "dev\"ice\n".into()));
    let mut session_a = api.snapshot();
    session_a.user_id = Some("user-a".into());
    session_a.token = Some("tok-a".into());
    api.set_session(session_a.clone());
    let gen_a = api.generation();

    let mut session_b = api.snapshot();
    session_b.user_id = Some("user-b".into());
    session_b.token = Some("tok-b".into());
    api.set_session(session_b);

    // Pinned call still uses session_a even after active session switched to session_b.
    api.report_progress_with(&session_a, gen_a, json!({"ItemId": "m1"}))
        .await
        .unwrap();

    // Unwatched error message says "marking unwatched" and percent-encodes item_id.
    let err = api.mark_watched("item/1", false).await.unwrap_err();
    assert!(format!("{err:#}").contains("marking unwatched"));
    server.await.unwrap();
}

#[tokio::test]
async fn query_items_with_total_forwards_start_index_and_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let url = reqwest::Url::parse(&format!(
            "http://test{}",
            read_request(&mut socket).await.target
        ))
        .unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/Users/user-a/Items");
        assert_eq!(
            (
                q.get("ParentId").map(String::as_str),
                q.get("StartIndex").map(String::as_str),
                q.get("Limit").map(String::as_str)
            ),
            (Some("lib-1"), Some("100"), Some("100"))
        );
        respond(
            &mut socket,
            r#"{"Items":[{"Id":"m-100","Type":"Movie"}],"TotalRecordCount":350}"#,
        )
        .await;
    });
    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut s = api.snapshot();
    (s.user_id, s.token) = (Some("user-a".into()), Some("tok".into()));
    api.set_session(s);
    let (items, total) = api
        .query_items_with_total(&ItemsQuery {
            parent_id: Some("lib-1"),
            item_types: LIBRARY_BROWSE_ITEM_TYPES,
            recursive: true,
            start_index: Some(100),
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((items.len(), total), (1, 350));
    server.await.unwrap();
}

#[test]
fn device_profile_declares_complete_mpv_subtitles_high_bitrate_and_hls_transcoding() {
    let p = device_profile();
    for k in ["MaxStreamingBitrate", "MaxStaticBitrate"] {
        assert!((500_000_000..=i64::from(i32::MAX)).contains(&p[k].as_i64().unwrap()));
    }
    assert!(p["DirectPlayProfiles"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["Type"] == "Video"));

    let subs = p["SubtitleProfiles"].as_array().unwrap();
    for fmt in
        "subrip srt webvtt vtt tx3g mov_text pgs pgssub dvdsub dvbsub vobsub ass ssa smi sami sub"
            .split_whitespace()
    {
        for m in ["Embed", "External"] {
            assert!(
                subs.iter().any(|x| x["Format"] == fmt && x["Method"] == m),
                "missing {m} {fmt}"
            );
        }
    }

    let tc = p["TranscodingProfiles"].as_array().unwrap();
    assert!(
        tc.len() >= 2
            && tc
                .iter()
                .all(|x| x["Protocol"] == "hls" && x["Container"] != "mkv")
    );
    let mp4 = tc.iter().find(|x| x["Container"] == "mp4").unwrap();
    let has = |f: &str, c: &str| mp4[f].as_str().unwrap().split(',').any(|v| v == c);
    assert!(["hevc", "av1", "h264"]
        .into_iter()
        .all(|c| has("VideoCodec", c)));
    assert!(["aac", "opus", "ac3", "eac3", "flac"]
        .into_iter()
        .all(|c| has("AudioCodec", c)));
    assert!(tc.iter().any(|x| x["Container"] == "ts"));
}

#[tokio::test]
async fn mark_watched_returns_user_data_dto_without_content_changed_storm() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut seen = Vec::new();
        for body in [
            Some(r#"{"Played":true,"PlaybackPositionTicks":0,"PlayCount":2}"#),
            Some(r#"{"Played":false,"PlaybackPositionTicks":0,"PlayCount":1}"#),
            None,
        ] {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            seen.push((req.method, req.target));
            match body {
                Some(json) => respond(&mut s, json).await,
                None => s
                    .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap(),
            }
        }
        seen
    });

    let (api, mut events) = Api::new(Client::new(&base, "device".into()));
    let mut session = api.snapshot();
    session.user_id = Some("user-a".into());
    session.token = Some("fixture-token".into());
    api.set_session(session);
    let expected_gen = api.generation();

    let watched = api.mark_watched("movie-1", true).await.unwrap();
    assert_eq!((watched.played, watched.play_count), (Some(true), Some(2)));
    assert!(matches!(
        events.try_recv(),
        Ok(ApiEvent::LocalUserDataChanged { generation, item_id, user_data })
            if generation == expected_gen && item_id == "movie-1" && user_data == watched
    ));
    assert!(events.try_recv().is_err());

    let unwatched = api.mark_watched("movie-1", false).await.unwrap();
    assert_eq!(unwatched.played, Some(false));
    assert!(matches!(
        events.try_recv(),
        Ok(ApiEvent::LocalUserDataChanged { .. })
    ));
    assert!(events.try_recv().is_err());

    let fallback = api.mark_watched("movie-2", true).await.unwrap();
    assert_eq!(fallback.played, Some(true));
    assert!(matches!(
        events.try_recv(),
        Ok(ApiEvent::LocalUserDataChanged { .. })
    ));
    assert!(events.try_recv().is_err());

    assert_eq!(
        server.await.unwrap(),
        vec![
            ("POST".into(), "/Users/user-a/PlayedItems/movie-1".into()),
            ("DELETE".into(), "/Users/user-a/PlayedItems/movie-1".into()),
            ("POST".into(), "/Users/user-a/PlayedItems/movie-2".into()),
        ]
    );
}

#[tokio::test]
async fn search_hints_and_delta_items_query_send_expected_params_and_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let r1 = read_request(&mut s1).await;
        let u1 = reqwest::Url::parse(&format!("http://t{}", r1.target)).unwrap();
        assert_eq!(u1.path(), "/Search/Hints");
        assert!(r1
            .header("authorization")
            .unwrap()
            .contains("Token=\"tok-a\""));
        assert!(!r1.target.contains("tok-a"));
        let q1: std::collections::HashMap<_, _> = u1.query_pairs().into_owned().collect();
        assert_eq!(q1.get("searchTerm").map(String::as_str), Some("dune"));
        assert_eq!(q1.get("userId").map(String::as_str), Some("user-a"));
        respond(
            &mut s1,
            r#"{"SearchHints":[{"Id":"m1","Name":"Dune","Type":"Movie","ProductionYear":2021,"PrimaryImageTag":"pt1"},{"Id":"p1","Name":"Denis","Type":"Person"}],"TotalRecordCount":1}"#,
        )
        .await;

        let (mut s2, _) = listener.accept().await.unwrap();
        let r2 = read_request(&mut s2).await;
        let u2 = reqwest::Url::parse(&format!("http://t{}", r2.target)).unwrap();
        assert_eq!(u2.path(), "/Users/user-a/Items");
        let q2: std::collections::HashMap<_, _> = u2.query_pairs().into_owned().collect();
        assert_eq!(
            q2.get("MinDateLastSaved").map(String::as_str),
            Some("2025-05-01T10:00:00.0000000Z")
        );
        assert_eq!(q2.get("StartIndex").map(String::as_str), Some("500"));
        assert_eq!(q2.get("Limit").map(String::as_str), Some("500"));
        assert_eq!(
            q2.get("EnableTotalRecordCount").map(String::as_str),
            Some("true")
        );
        assert!(q2.get("Fields").unwrap().contains("DateLastSaved"));
        respond(&mut s2, r#"{"Items":[],"TotalRecordCount":500}"#).await;
    });

    let (api, _) = Api::new(Client::new(&base, "dev".into()));
    let mut s = api.snapshot();
    s.user_id = Some("user-a".into());
    s.token = Some("tok-a".into());
    api.set_session(s);
    let (session, gen) = api.snapshot_with_generation();

    let (hints, total) = api.search_hints(&session, gen, "dune", 50).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].id.as_deref(), Some("m1"));
    assert_eq!(hints[0].image_tag("Primary").as_deref(), Some("pt1"));

    let (items, total) = api
        .query_items_with_session(
            &session,
            gen,
            &ItemsQuery {
                parent_id: Some("lib-1"),
                item_types: LIBRARY_BROWSE_ITEM_TYPES,
                recursive: true,
                min_date_last_saved: Some("2025-05-01T10:00:00.0000000Z"),
                fields: Some(FIELD_LIBRARY_SYNC),
                start_index: Some(500),
                limit: Some(500),
                enable_total_record_count: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(items.is_empty() && total == 500);
    server.await.unwrap();
}

#[cfg(unix)]
mod tls_trust_alignment_tests {
    use super::*;
    use futures_util::SinkExt;
    use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    use std::process::Command;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::{accept_hdr_async, tungstenite::Message};

    #[test]
    fn https_and_wss_share_os_trust_store_and_client_new_defers_tls_init() {
        let dir = std::env::temp_dir().join(format!("plenka-tls-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let script = format!(
            "printf 'basicConstraints=critical,CA:FALSE\\nkeyUsage=critical,digitalSignature\\nextendedKeyUsage=serverAuth\\nsubjectAltName=DNS:localhost,IP:127.0.0.1\\n' >\"{d}/leaf.ext\"\n\
             for n in ca bad; do openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout \"{d}/$n.key\" -out \"{d}/$n.pem\" -days 1 -subj \"/CN=$n\" -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign; done\n\
             openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout \"{d}/leaf.key\" -out \"{d}/leaf.csr\" -subj /CN=localhost\n\
             openssl x509 -req -in \"{d}/leaf.csr\" -CA \"{d}/ca.pem\" -CAkey \"{d}/ca.key\" -CAcreateserial -out \"{d}/leaf.pem\" -days 1 -extfile \"{d}/leaf.ext\""
        );
        let setup = Command::new("sh")
            .args(["-eu", "-c", &script])
            .output()
            .unwrap();
        assert!(
            setup.status.success(),
            "{}",
            String::from_utf8_lossy(&setup.stderr)
        );

        for (mode, ca) in [
            ("trusted", dir.join("ca.pem")),
            ("untrusted", dir.join("bad.pem")),
        ] {
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "api::session_contract_tests::tls_trust_alignment_tests::tls_alignment_child",
                    "--nocapture",
                ])
                .env("PLENKA_TLS_TEST_MODE", mode)
                .env("PLENKA_TLS_DIR", &dir)
                .env("SSL_CERT_FILE", ca)
                .env("NO_PROXY", "127.0.0.1,localhost")
                .env("no_proxy", "127.0.0.1,localhost")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn tls_alignment_child() {
        let Ok(mode) = std::env::var("PLENKA_TLS_TEST_MODE") else {
            return;
        };
        let dir = std::path::PathBuf::from(std::env::var_os("PLENKA_TLS_DIR").unwrap());
        let certs: Vec<_> = CertificateDer::pem_file_iter(dir.join("leaf.pem"))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_file(dir.join("leaf.key")).unwrap();
        let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(SHARED_TLS_CONFIG.get().is_none());
        let (api, mut events) = Api::new(Client::new(
            &format!("https://localhost:{port}"),
            "dev".into(),
        ));
        assert!(SHARED_TLS_CONFIG.get().is_none());
        let mut s = api.snapshot();
        (s.user_id, s.token) = (Some("u1".into()), Some("tls-tok".into()));
        api.set_session(s.clone());

        if mode == "trusted" {
            let srv = tokio::spawn(async move {
                for (path, body) in [
                    (
                        "/System/Info/Public",
                        r#"{"ServerName":"LAN TLS","Id":"id"}"#,
                    ),
                    (
                        "/Users/u1/Views?ImageTypeLimit=1&EnableImageTypes=Primary",
                        r#"{"Items":[]}"#,
                    ),
                    (
                        "/Items/m1/Images/Logo?maxWidth=640&format=Webp&quality=85&tag=t1",
                        "RIFF",
                    ),
                ] {
                    let mut tls = acceptor
                        .accept(listener.accept().await.unwrap().0)
                        .await
                        .unwrap();
                    assert_eq!(read_request(&mut tls).await.target, path);
                    respond(&mut tls, body).await;
                }
                let tls = acceptor
                    .accept(listener.accept().await.unwrap().0)
                    .await
                    .unwrap();
                let mut ws = accept_hdr_async(tls, |_: &_, r| Ok(r)).await.unwrap();
                ws.send(Message::Text(
                    r#"{"MessageType":"UserDataChanged","Data":{}}"#.into(),
                ))
                .await
                .unwrap();
                ws.close(None).await.unwrap();
            });
            api.warm_http_client().await;
            assert_eq!(
                check_public_info(&format!("https://127.0.0.1:{port}"))
                    .await
                    .unwrap()
                    .name
                    .as_deref(),
                Some("LAN TLS")
            );
            assert!(api.views().await.unwrap().is_empty());
            assert_eq!(
                api.image_bytes("m1", "Logo", Some("t1"), 640)
                    .await
                    .unwrap()
                    .as_ref(),
                b"RIFF"
            );
            api.websocket_once(s, api.generation()).await.unwrap();
            assert!(matches!(
                events.recv().await,
                Some(ApiEvent::WebSocketConnected)
            ));
            assert!(matches!(
                events.recv().await,
                Some(ApiEvent::ContentChanged { .. })
            ));
            srv.await.unwrap();
        } else {
            let srv = tokio::spawn(async move {
                for _ in 0..2 {
                    if let Ok((t, _)) = listener.accept().await {
                        let _ = acceptor.accept(t).await;
                    }
                }
            });
            assert!(api.views().await.is_err());
            assert!(api.websocket_once(s, api.generation()).await.is_err());
            srv.abort();
        }
    }

    #[tokio::test]
    async fn cached_dns_preserves_local_mdns_and_caches_nss_fallback() {
        use hickory_resolver::config::{
            ConnectionConfig, NameServerConfig, ResolveHosts, ResolverConfig,
        };
        use reqwest::dns::Resolve;
        assert!(is_local_mdns("jellyfin.local") && is_local_mdns("JELLYFIN.LOCAL."));
        assert!(
            !is_local_mdns("media.example.com")
                && !is_local_mdns("local")
                && !is_local_mdns(".local")
        );

        let mdns_addr: SocketAddr = "192.0.2.10:0".parse().unwrap();
        let mdns = CachedDnsResolver::default();
        let first: Vec<_> = mdns
            .resolve_with("JELLYFIN.LOCAL.", |_| async move { Ok(vec![mdns_addr]) })
            .await
            .unwrap()
            .collect();
        assert_eq!(first, vec![mdns_addr]);
        assert!(mdns.hickory.get().is_none());
        let cached: Vec<_> = mdns
            .resolve_with("jellyfin.local", |_| async { panic!("must hit nss_cache") })
            .await
            .unwrap()
            .collect();
        assert_eq!(cached, vec![mdns_addr]);

        // Stalled upstream DNS must time out promptly and fall back to cached OS NSS.
        let blackhole = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut conn = ConnectionConfig::udp();
        conn.port = blackhole.local_addr().unwrap().port();
        let ns = NameServerConfig::new(blackhole.local_addr().unwrap().ip(), true, vec![conn]);
        let mut b = hickory_resolver::TokioResolver::builder_with_config(
            ResolverConfig::from_parts(None, vec![], vec![ns]),
            hickory_resolver::net::runtime::TokioRuntimeProvider::default(),
        );
        b.options_mut().use_hosts_file = ResolveHosts::Never;
        b.options_mut().timeout = Duration::from_secs(5);
        b.options_mut().attempts = 3;
        let stalled = CachedDnsResolver {
            hickory: Arc::new(OnceLock::from(Some(b.build().unwrap()))),
            nss_cache: Arc::new(Mutex::new(HashMap::new())),
            hickory_timeout: Duration::from_millis(50),
        };
        let nss_addr: SocketAddr = "192.0.2.20:0".parse().unwrap();
        let started = Instant::now();
        let addrs: Vec<_> = stalled
            .resolve_with("jellyfin.internal", |_| async move { Ok(vec![nss_addr]) })
            .await
            .unwrap()
            .collect();
        assert_eq!(addrs, vec![nss_addr]);
        assert!(
            started.elapsed() >= Duration::from_millis(40)
                && started.elapsed() < Duration::from_secs(1)
        );
        let hit: Vec<_> = stalled
            .resolve_with("jellyfin.internal", |_| async {
                panic!("must hit nss_cache")
            })
            .await
            .unwrap()
            .collect();
        assert_eq!(hit, vec![nss_addr]);
        assert!(CachedDnsResolver::default()
            .resolve("localhost".parse().unwrap())
            .await
            .unwrap()
            .next()
            .is_some());
    }
}

#[tokio::test]
async fn http_requests_advertise_and_decompress_gzip_brotli_and_zstd() {
    // Static gzip/br/zstd fixtures for `{"Items":[{"Id":"m1"}],"TotalRecordCount":1}`.
    const GZIP: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xab\x56\xf2\x2c\x49\xcd\x2d\x56\xb2\x8a\xae\x56\xf2\x4c\x51\xb2\x52\xca\x35\x54\xaa\x8d\xd5\x51\x0a\xc9\x2f\x49\xcc\x09\x4a\x4d\xce\x2f\x4a\x71\xce\x2f\xcd\x2b\x51\xb2\x32\xac\x05\x00\x08\x11\xfa\x17\x2c\x00\x00\x00";
    const BR: &[u8] = b"\x8f\x15\x80\x7b\x22\x49\x74\x65\x6d\x73\x22\x3a\x5b\x7b\x22\x49\x64\x22\x3a\x22\x6d\x31\x22\x7d\x5d\x2c\x22\x54\x6f\x74\x61\x6c\x52\x65\x63\x6f\x72\x64\x43\x6f\x75\x6e\x74\x22\x3a\x31\x7d\x03";
    const ZSTD: &[u8] = b"\x28\xb5\x2f\xfd\x04\x58\x61\x01\x00\x7b\x22\x49\x74\x65\x6d\x73\x22\x3a\x5b\x7b\x22\x49\x64\x22\x3a\x22\x6d\x31\x22\x7d\x5d\x2c\x22\x54\x6f\x74\x61\x6c\x52\x65\x63\x6f\x72\x64\x43\x6f\x75\x6e\x74\x22\x3a\x31\x7d\x64\x8e\xea\x9b";

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (encoding, body) in [("gzip", GZIP), ("br", BR), ("zstd", ZSTD)] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = read_request(&mut socket).await;
            let ae = req.header("accept-encoding").unwrap().to_ascii_lowercase();
            assert!(ae.contains("gzip") && ae.contains("br") && ae.contains("zstd"));
            assert!(req.target.contains("EnableTotalRecordCount=true"));
            respond_encoded(&mut socket, encoding, body).await;
        }
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_request(&mut socket).await;
        assert!(req.header("accept-encoding").unwrap().contains("gzip"));
        respond(&mut socket, r#"{"ServerName":"Home Jellyfin"}"#).await;
    });

    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut s = api.snapshot();
    s.user_id = Some("user-a".into());
    s.token = Some("tok".into());
    api.set_session(s);
    for _ in 0..3 {
        let (items, total) = api
            .query_items_with_total(&ItemsQuery::new())
            .await
            .unwrap();
        assert_eq!((items[0].id.as_deref(), total), (Some("m1"), 1));
    }
    assert_eq!(
        check_public_info(&base).await.unwrap().name.as_deref(),
        Some("Home Jellyfin")
    );
    server.await.unwrap();
}

#[tokio::test]
async fn next_up_for_series_and_image_requests_send_optimized_query_params() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let req = read_request(&mut socket).await;
        let url = reqwest::Url::parse(&format!("http://test{}", req.target)).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/Shows/NextUp");
        assert_eq!(q["SeriesId"], "series-a");
        assert_eq!(q["Limit"], "1");
        assert_eq!(q["EnableTotalRecordCount"], "false");
        assert_eq!(q["ImageTypeLimit"], "1");
        assert_eq!(q["EnableImageTypes"], "Primary");
        assert_eq!(q["Fields"], FIELD_INFO);
        respond(&mut socket, r#"{"Items":[{"Id":"ep-5"}]}"#).await;

        for kind in ["Primary", "Thumb", "Backdrop", "Logo"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = read_request(&mut socket).await;
            let url = reqwest::Url::parse(&format!("http://test{}", req.target)).unwrap();
            let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(url.path(), format!("/Items/item-1/Images/{kind}"));
            assert_eq!(
                (q["maxWidth"].as_str(), q["quality"].as_str()),
                ("480", "85")
            );
            assert_eq!(q.get("format").map(String::as_str), Some("Webp"));
            respond(&mut socket, "img").await;
        }
    });

    let (api, _) = Api::new(Client::new(&base, "device".into()));
    let mut s = api.snapshot();
    s.user_id = Some("user-a".into());
    s.token = Some("tok".into());
    api.set_session(s);
    let next = api.next_up_for_series("series-a", 1).await.unwrap();
    assert_eq!(next[0].id.as_deref(), Some("ep-5"));
    for kind in ["Primary", "Thumb", "Backdrop", "Logo"] {
        let bytes = api
            .image_bytes("item-1", kind, Some("t"), 480)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), b"img");
    }
    server.await.unwrap();
}
