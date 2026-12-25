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
