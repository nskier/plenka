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

pub(crate) async fn read_request(socket: &mut tokio::net::TcpStream) -> Request {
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

pub(crate) async fn respond(socket: &mut tokio::net::TcpStream, body: &str) {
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
        for kind in ["Seasons", "Episodes"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let url = reqwest::Url::parse(&format!("http://test{}", request.target)).unwrap();
            assert_eq!(url.path(), format!("/Shows/series-a/{kind}"));
            let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(query.get("UserId").map(String::as_str), Some("user-a"));
            assert_eq!(
                query.get("EnableUserData").map(String::as_str),
                Some("true")
            );
            assert!(request
                .header("authorization")
                .unwrap()
                .contains("Token=\"fixture-token\""));
            respond(
                &mut socket,
                r#"{"Items":[{"Id":"item-a","UserData":{"Played":true,"UnplayedItemCount":0}}]}"#,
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
        assert_eq!(request.target, "/Users/user-a/Views");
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
        assert_eq!(url.path(), "/Users/user-a/Items");
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            query.get("IncludeItemTypes"),
            Some(&"Episode,Movie".to_string())
        );
        assert_eq!(query.get("Filters"), Some(&"IsResumable".to_string()));
        assert_eq!(query.get("Limit"), Some(&"15".to_string()));
        assert_eq!(query.get("SortBy"), Some(&"DatePlayed".to_string()));
        assert_eq!(query.get("SortOrder"), Some(&"Descending".to_string()));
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
        assert!(query
            .get("fields")
            .is_some_and(|fields| fields.contains("Trickplay") && fields.contains("MediaStreams")));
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
        for _ in 0..8 {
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
        assert!(api.next_up(10).await.is_err());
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

    for _ in 0..8 {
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
