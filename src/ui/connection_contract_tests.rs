use super::*;
use crate::api::session_contract_tests::{read_request, respond};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn widgets(root: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> {
    let mut found = vec![root.as_ref().clone()];
    for child in crate::ui::children(root) {
        found.extend(widgets(&child));
    }
    found
}

fn button(root: &impl IsA<gtk::Widget>, text: &str) -> gtk::Button {
    widgets(root)
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| {
            button.label().as_deref() == Some(text)
                || button.tooltip_text().as_deref() == Some(text)
        })
        .unwrap_or_else(|| panic!("missing button: {text}"))
}

fn activate_row(root: &impl IsA<gtk::Widget>, title: &str) {
    widgets(root)
        .into_iter()
        .filter_map(|widget| widget.downcast::<adw::ActionRow>().ok())
        .find(|row| row.title() == title)
        .unwrap_or_else(|| panic!("missing row: {title}"))
        .emit_by_name::<()>("activated", &[]);
}

fn entry(root: &impl IsA<gtk::Widget>, title: &str) -> adw::EntryRow {
    widgets(root)
        .into_iter()
        .filter_map(|widget| widget.downcast::<adw::EntryRow>().ok())
        .find(|row| row.title() == title)
        .unwrap_or_else(|| panic!("missing entry: {title}"))
}

fn has_label(root: &impl IsA<gtk::Widget>, text: &str) -> bool {
    widgets(root)
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .any(|label| label.text() == text)
}

fn wait_until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let context = glib::MainContext::default();
        while context.pending() {
            context.iteration(false);
        }
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "GTK interaction timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "requires a GTK display; run with the Broadway backend or a desktop session"]
fn server_account_navigation_password_and_quick_connect() {
    if std::env::var_os("JELLYFIN_UI_CONTRACT_CHILD").is_none() {
        let root = std::env::temp_dir().join(format!("plenka-ui-contract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ui::app::connection_contract_tests::server_account_navigation_password_and_quick_connect",
                "--ignored",
                "--nocapture",
            ])
            .env("JELLYFIN_UI_CONTRACT_CHILD", "1")
            .env("XDG_CONFIG_HOME", &root)
            .env("XDG_CACHE_HOME", &root)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    use std::os::unix::fs::MetadataExt;

    adw::init().unwrap();
    let keyring_writes = crate::config::install_test_keyring();
    let listener = runtime()
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let polls = Arc::new(AtomicUsize::new(0));
    let count = polls.clone();
    let fixture = runtime().spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let count = count.clone();
            runtime().spawn(async move {
                let request = read_request(&mut socket).await;
                let response = if request.target.ends_with("/System/Info/Public") {
                    r#"{"ServerName":"Extra Server","Id":"server-c"}"#
                } else if request.target.ends_with("/Users/AuthenticateByName") {
                    assert!(request.target.starts_with("/c/"));
                    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
                    assert_eq!(body["username"], "New User");
                    assert_eq!(body["Pw"], "fixture-password");
                    r#"{"AccessToken":"new-user-token","User":{"Id":"new-c","Name":"New User"}}"#
                } else if request.target.ends_with("/QuickConnect/Enabled") {
                    "true"
                } else if request.target.ends_with("/QuickConnect/Initiate") {
                    r#"{"Authenticated":false,"Secret":"fixture-secret","Code":"123456"}"#
                } else if request.target.contains("/QuickConnect/Connect?") {
                    count.fetch_add(1, Ordering::Relaxed);
                    r#"{"Authenticated":true}"#
                } else if request.target.ends_with("/Users/AuthenticateWithQuickConnect") {
                    assert!(request.target.starts_with("/c/"));
                    r#"{"AccessToken":"quick-user-token","User":{"Id":"quick-c","Name":"Quick User"}}"#
                } else if request.target.ends_with("/Users/alice-a/Views") {
                    assert!(request.header("authorization").unwrap().contains("Token=\"alice-token\""));
                    r#"{"Items":[{"Id":"lib-movies","Name":"Movies","CollectionType":"movies","Type":"CollectionFolder"}]}"#
                } else {
                    if request.target.ends_with("/Users/bob-b/Views") {
                        assert!(request.header("authorization").unwrap().contains("Token=\"bob-token\""));
                    }
                    r#"{"Items":[]}"#
                };
                respond(&mut socket, response).await;
            });
        }
    });

    let alice = SavedAccount {
        username: "Alice".into(),
        user_id: "alice-a".into(),
    };
    let bob = SavedAccount {
        username: "Bob".into(),
        user_id: "bob-b".into(),
    };
    let server_a = SavedServer {
        name: "Server A".into(),
        url: format!("{base}/a"),
        id: Some("server-a".into()),
        accounts: vec![alice.clone()],
    };
    let server_b = SavedServer {
        name: "Server B".into(),
        url: format!("{base}/b"),
        id: Some("server-b".into()),
        accounts: vec![bob.clone()],
    };
    let config = StoredConfig {
        servers: vec![server_a.clone(), server_b.clone()],
        ..Default::default()
    };
    let alice_config = config.account_config(&server_a, &alice);
    let bob_config = config.account_config(&server_b, &bob);
    alice_config.store_token("alice-token", true).unwrap();
    bob_config.store_token("bob-token", true).unwrap();
    config.save().unwrap();

    let application = adw::Application::builder()
        .application_id("com.nskier.plenka.connection-test")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    application.register(None::<&gio::Cancellable>).unwrap();
    let controller = build_views(&application);
    let window = application
        .active_window()
        .unwrap()
        .downcast::<adw::ApplicationWindow>()
        .unwrap();
    wait_until(|| has_label(&window, "Servers"));
    activate_row(&window, "Server A");
    assert!(has_label(&window, "Accounts"));
    activate_row(&window, "Alice");
    wait_until(|| controller.borrow().stack.visible_child_name().as_deref() == Some("main"));
    assert_eq!(
        controller.borrow().api.snapshot().user_id.as_deref(),
        Some("alice-a")
    );
    // Simulate cold restart with saved Alice session: auto-login reuses preloaded
    // libraries without rewriting config.json, token fallback files, or keyring.
    {
        let stamp = |p: &std::path::Path| {
            let m = std::fs::metadata(p).unwrap();
            (m.ino(), m.mtime(), m.mtime_nsec())
        };
        let token_stamps = || {
            let mut entries: Vec<_> = std::fs::read_dir(crate::config::config_dir().join("tokens"))
                .unwrap()
                .map(|e| {
                    let p = e.unwrap().path();
                    (p.clone(), stamp(&p))
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries
        };
        let cfg_path = crate::config::config_path();
        let (cfg_before, toks_before, writes_before) = (
            stamp(&cfg_path),
            token_stamps(),
            keyring_writes.load(Ordering::SeqCst),
        );
        let auto_ctrl = build_views(&application);
        let auto_win = application
            .windows()
            .into_iter()
            .find(|w| w != window.upcast_ref::<gtk::Window>())
            .unwrap();
        wait_until(|| auto_ctrl.borrow().stack.visible_child_name().as_deref() == Some("main"));
        assert_eq!(
            auto_ctrl.borrow().api.snapshot().user_id.as_deref(),
            Some("alice-a")
        );
        assert_eq!(auto_ctrl.borrow().libraries.len(), 1);
        assert_eq!(stamp(&cfg_path), cfg_before);
        assert_eq!(token_stamps(), toks_before);
        assert_eq!(keyring_writes.load(Ordering::SeqCst), writes_before);
        auto_win.close();
    }
    button(&window, "Back to Accounts").emit_clicked();
    assert!(!controller.borrow().api.is_authenticated());
    assert!(has_label(&window, "Accounts"));
    assert_eq!(
        alice_config.load_token(true).as_deref(),
        Some("alice-token")
    );
    button(&window, "Back to Servers").emit_clicked();
    activate_row(&window, "Server B");
    activate_row(&window, "Bob");
    wait_until(|| controller.borrow().api.snapshot().user_id.as_deref() == Some("bob-b"));
    assert_eq!(controller.borrow().api.snapshot().base_url, server_b.url);
    button(&window, "Back to Accounts").emit_clicked();
    button(&window, "Back to Servers").emit_clicked();

    button(&window, "Add a server").emit_clicked();
    let dialog = window.visible_dialog().unwrap();
    assert!(has_label(&dialog, "Scanning the local network…"));
    entry(&dialog, "Server URL").set_text(&format!("{base}/c"));
    button(&dialog, "Add server").emit_clicked();
    wait_until(|| {
        controller.borrow().selected_server.as_deref() == Some(format!("{base}/c").as_str())
    });
    assert_eq!(controller.borrow().config.servers.len(), 3);

    button(&window, "Add an account").emit_clicked();
    let dialog = window.visible_dialog().unwrap();
    entry(&dialog, "Username").set_text("New User");
    widgets(&dialog)
        .into_iter()
        .find_map(|widget| widget.downcast::<adw::PasswordEntryRow>().ok())
        .unwrap()
        .set_text("fixture-password");
    button(&dialog, "Sign in").emit_clicked();
    wait_until(|| controller.borrow().api.snapshot().user_id.as_deref() == Some("new-c"));
    button(&window, "Back to Accounts").emit_clicked();

    button(&window, "Add an account").emit_clicked();
    let dialog = window.visible_dialog().unwrap();
    button(&dialog, "Quick Connect").emit_clicked();
    wait_until(|| has_label(&dialog, "123456"));
    dialog.force_close();
    let deadline = Instant::now() + Duration::from_millis(2300);
    wait_until(|| Instant::now() >= deadline);
    assert_eq!(
        polls.load(Ordering::Relaxed),
        0,
        "closed Quick Connect dialog kept polling"
    );

    button(&window, "Add an account").emit_clicked();
    let dialog = window.visible_dialog().unwrap();
    button(&dialog, "Quick Connect").emit_clicked();
    wait_until(|| controller.borrow().api.snapshot().user_id.as_deref() == Some("quick-c"));
    assert_eq!(polls.load(Ordering::Relaxed), 1);
    wait_until(|| {
        StoredConfig::load()
            .servers
            .get(2)
            .is_some_and(|server| server.accounts.len() == 2)
    });
    assert_eq!(
        alice_config.load_token(true).as_deref(),
        Some("alice-token")
    );
    assert_eq!(bob_config.load_token(true).as_deref(), Some("bob-token"));
    controller.borrow_mut().logout();
    assert!(has_label(&window, "Accounts"));
    assert_eq!(
        alice_config.load_token(true).as_deref(),
        Some("alice-token")
    );
    assert_eq!(bob_config.load_token(true).as_deref(), Some("bob-token"));
    fixture.abort();
    window.close();
}

#[test]
#[ignore = "requires a GTK display; run with the Broadway backend or a desktop session"]
fn login_perf_zero_rtt_startup_and_series_to_detail_handoff() {
    use std::sync::{atomic::AtomicBool, Mutex};
    use tokio::io::AsyncWriteExt;

    if std::env::var_os("JELLYFIN_LOGIN_PERF_CHILD").is_none() {
        let root = std::env::temp_dir().join(format!("plenka-login-perf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ui::app::connection_contract_tests::login_perf_zero_rtt_startup_and_series_to_detail_handoff", "--ignored", "--nocapture"])
            .env("JELLYFIN_LOGIN_PERF_CHILD", "1")
            .env("XDG_CONFIG_HOME", &root)
            .env("XDG_CACHE_HOME", &root)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }

    adw::init().unwrap();
    keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
    let listener = runtime()
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(tokio::sync::Notify::new());
    let hold = Arc::new(AtomicBool::new(false));
    let reject = Arc::new(AtomicBool::new(false));
    let (t_s, g_s, h_s, r_s) = (seen.clone(), gate.clone(), hold.clone(), reject.clone());
    let fixture = runtime().spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (t, g, h, r) = (t_s.clone(), g_s.clone(), h_s.clone(), r_s.clone());
            runtime().spawn(async move {
                let req = read_request(&mut sock).await;
                t.lock().unwrap().push(req.target.clone());
                let body = match req.target.as_str() {
                    p if p.split('?').next() == Some("/Users/alice-a/Views") => {
                        if h.load(Ordering::Acquire) {
                            g.notified().await;
                        }
                        if r.load(Ordering::Acquire) {
                            let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            return;
                        }
                        r#"{"Items":[{"Id":"lib-movies","Name":"Movies","Type":"CollectionFolder","CollectionType":"movies"},{"Id":"lib-shows","Name":"Shows","Type":"CollectionFolder","CollectionType":"tvshows"}]}"#
                    }
                    p if p.starts_with("/Users/alice-a/Items/show-1") => r#"{"Id":"show-1","Name":"Severance","Type":"Series"}"#,
                    p if p.starts_with("/Shows/show-1/Seasons") => r#"{"Items":[{"Id":"season-1","Name":"Season 1","IndexNumber":1,"SeriesId":"show-1"}]}"#,
                    p if p.starts_with("/Shows/show-1/Episodes") => r#"{"Items":[{"Id":"ep-1","Name":"Pilot","Type":"Episode","SeriesId":"show-1","SeriesName":"Severance","SeasonId":"season-1","SeasonName":"Season 1","ParentId":"season-1","ParentIndexNumber":1,"IndexNumber":1}]}"#,
                    p if p.starts_with("/Users/alice-a/Items/ep-1") => r#"{"Id":"ep-1","Name":"Pilot","Type":"Episode","SeriesId":"show-1","SeriesName":"Severance","SeasonId":"season-1","SeasonName":"Season 1","ParentId":"season-1","ParentIndexNumber":1,"IndexNumber":1}"#,
                    p if p.starts_with("/Users/alice-a/Items?") => r#"{"Items":[{"Id":"movie-1","Name":"Arrival","Type":"Movie","ProductionYear":2016}],"TotalRecordCount":1}"#,
                    _ => r#"{"Items":[]}"#,
                };
                respond(&mut sock, body).await;
            });
        }
    });

    let alice = SavedAccount {
        username: "Alice".into(),
        user_id: "alice-a".into(),
    };
    let server = SavedServer {
        name: "Server A".into(),
        url: base.clone(),
        id: Some("server-a".into()),
        accounts: vec![alice.clone()],
    };
    let config = StoredConfig {
        server_url: Some(base.clone()),
        server_name: Some("Server A".into()),
        server_id: Some("server-a".into()),
        username: Some("Alice".into()),
        user_id: Some("alice-a".into()),
        servers: vec![server.clone()],
        ..Default::default()
    };
    config
        .account_config(&server, &alice)
        .store_token("alice-token", true)
        .unwrap();
    config.save().unwrap();

    // Seed cached series & detail in SQLite to prove login makes 0 refresh_cached_* storm calls.
    let scope = CacheScope::new(&base, "alice-a").unwrap();
    runtime().block_on(async {
        let sc = scope.clone();
        let series_item = BaseItemDto {
            id: Some("cached-series-0".into()),
            type_field: Some("Series".into()),
            ..Default::default()
        };
        let mv = BaseItemDto {
            id: Some("cached-detail-0".into()),
            type_field: Some("Movie".into()),
            ..Default::default()
        };
        let _ = cache::with_store(move |s| s.upsert_items(&sc, &[series_item, mv], true)).await;
    });
    let launch = |id: &str| {
        let app = adw::Application::builder()
            .application_id(id)
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let ctrl = build_views(&app);
        (app, ctrl)
    };
    let count = |needle: &str| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|t| t.contains(needle))
            .count()
    };
    let pause = |ms| {
        let t = Instant::now() + Duration::from_millis(ms);
        wait_until(|| Instant::now() >= t);
    };

    // 1. Cold login: 1 /Views, 0 refresh_cached_* storm calls; Series -> Detail makes 0 /Episodes calls.
    let (app1, ctrl1) = launch("com.nskier.plenka.login-perf-1");
    wait_until(|| ctrl1.borrow().stack.visible_child_name().as_deref() == Some("main"));
    wait_until(|| {
        let sc = scope.clone();
        runtime()
            .block_on(cache::with_store(move |s| {
                s.get_collection(&sc, "home:views")
            }))
            .flatten()
            .is_some()
    });
    pause(200);
    assert_eq!(count("/Users/alice-a/Views"), 1);
    assert_eq!(count("cached-series-") + count("cached-detail-"), 0);

    ctrl1
        .borrow_mut()
        .open_item("show-1", "Severance", "Series");
    wait_until(|| {
        ctrl1.borrow().nav_entries.iter().any(
            |e| matches!(e, NavEntry::Series { view, .. } if view.episode_seed("ep-1").is_some()),
        )
    });
    seen.lock().unwrap().clear();
    ctrl1.borrow_mut().open_item("ep-1", "Pilot", "Episode");
    wait_until(|| count("/Users/alice-a/Items/ep-1") > 0);
    pause(150);
    assert_eq!(count("/Episodes"), 0);
    if let Some(w) = app1.active_window() {
        w.close();
    }

    // 2. Warm 0-RTT startup enters "main" with cached libraries BEFORE /Views returns, then makes 1 /Views.
    seen.lock().unwrap().clear();
    hold.store(true, Ordering::Release);
    let (app2, ctrl2) = launch("com.nskier.plenka.login-perf-2");
    wait_until(|| ctrl2.borrow().stack.visible_child_name().as_deref() == Some("main"));
    assert_eq!(ctrl2.borrow().libraries.len(), 2);
    hold.store(false, Ordering::Release);
    gate.notify_waiters();
    pause(200);
    assert_eq!(count("/Users/alice-a/Views"), 1);
    if let Some(w) = app2.active_window() {
        w.close();
    }

    // 3. 401 on optimistic /Views validation falls back to login cleanly.
    reject.store(true, Ordering::Release);
    let (app3, ctrl3) = launch("com.nskier.plenka.login-perf-3");
    wait_until(|| {
        ctrl3.borrow().stack.visible_child_name().as_deref() == Some("login")
            && !ctrl3.borrow().api.is_authenticated()
    });
    if let Some(w) = app3.active_window() {
        w.close();
    }
    fixture.abort();
}
