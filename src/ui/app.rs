use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::gio;
use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use adw::prelude::*;
use async_channel::bounded;
use tokio::sync::{mpsc, oneshot};

use crate::api::models::{BaseItemDto, LibraryChangeDelta, UserDataChangeItem};
use crate::api::{Api, ApiEvent, Client, Session};
use crate::config::{SavedAccount, SavedServer, StoredConfig};
use crate::playback::{self, PlaybackManager, PlaybackRequest};
use crate::ui::cache::{self, CacheScope};
use crate::ui::detail::{DetailSeed, DetailView};
use crate::ui::home::{self, HomeView};
use crate::ui::library::LibraryView;
use crate::ui::login::{LoginAction, LoginPage};
use crate::ui::preferences;
use crate::ui::search::SearchView;
use crate::ui::season::SeasonView;
use crate::ui::series::SeriesView;
use crate::ui::sync::{SyncCoalescer, CONTENT_CHANGE_DEBOUNCE};
use crate::ui::task::TaskSlot;
use crate::ui::{runtime, Navigate, Play};

type AppRef = Rc<RefCell<App>>;
type AppWeak = Weak<RefCell<App>>;

#[cfg(test)]
#[path = "connection_contract_tests.rs"]
mod connection_contract_tests;

enum NavEntry {
    Detail {
        page: adw::NavigationPage,
        view: DetailView,
        item_id: String,
        item_name: String,
    },
    Series {
        page: adw::NavigationPage,
        view: SeriesView,
        item_id: String,
        item_name: String,
    },
    Season {
        page: adw::NavigationPage,
        view: SeasonView,
        item_id: String,
        item_name: String,
    },
    Folder {
        page: adw::NavigationPage,
        view: LibraryView,
        item_id: String,
        item_name: String,
    },
}

impl NavEntry {
    fn page(&self) -> &adw::NavigationPage {
        match self {
            Self::Detail { page, .. }
            | Self::Series { page, .. }
            | Self::Season { page, .. }
            | Self::Folder { page, .. } => page,
        }
    }
}

struct SuppressTabNotify(Rc<Cell<bool>>, bool);

impl SuppressTabNotify {
    fn enter(flag: &Rc<Cell<bool>>) -> Self {
        Self(flag.clone(), flag.replace(true))
    }
}

impl Drop for SuppressTabNotify {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

struct NavigationShell {
    toolbar: adw::ToolbarView,
    root_stack: adw::ViewStack,
    nav: adw::NavigationView,
    root_page: adw::NavigationPage,
    switcher: adw::ViewSwitcher,
    switcher_bar: adw::ViewSwitcherBar,
    header: adw::HeaderBar,
    back_button: gtk::Button,
    search_button: gtk::Button,
    menu_button: gtk::MenuButton,
    resync_button: gtk::Button,
    main_widget: gtk::Widget,
}

enum ConfigSaveMsg {
    Save(
        Box<StoredConfig>,
        Option<async_channel::Sender<anyhow::Error>>,
    ),
    Flush(oneshot::Sender<()>),
}

/// Serialized off-main-thread `StoredConfig::save()` worker that coalesces
/// bursts to the latest snapshot so `fsync` never stalls the GLib main thread.
#[derive(Clone)]
struct ConfigSaver(mpsc::UnboundedSender<ConfigSaveMsg>);

impl ConfigSaver {
    fn new() -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel();
        runtime().spawn(async move {
            while let Some(msg) = rx.recv().await {
                match msg {
                    ConfigSaveMsg::Save(mut config, mut on_error) => {
                        let mut flushers = Vec::new();
                        while let Ok(next) = rx.try_recv() {
                            match next {
                                ConfigSaveMsg::Save(newer, err_tx) => {
                                    config = newer;
                                    on_error = err_tx.or(on_error);
                                }
                                ConfigSaveMsg::Flush(done) => flushers.push(done),
                            }
                        }
                        let res = tokio::task::spawn_blocking(move || config.save()).await;
                        if let Some(tx) = on_error {
                            match res {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => {
                                    let _ = tx.send(err).await;
                                }
                                Err(err) => {
                                    let _ =
                                        tx.send(anyhow::anyhow!("config save failed: {err}")).await;
                                }
                            }
                        }
                        for done in flushers {
                            let _ = done.send(());
                        }
                    }
                    ConfigSaveMsg::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self(tx)
    }

    fn save(&self, config: StoredConfig, toast: Option<(&adw::ToastOverlay, &'static str)>) {
        let on_error = toast.map(|(toast, prefix)| {
            let (tx, rx) = bounded::<anyhow::Error>(1);
            let toast_weak = toast.downgrade();
            glib::spawn_future_local(async move {
                if let Ok(err) = rx.recv().await {
                    if let Some(toast) = toast_weak.upgrade() {
                        toast.add_toast(adw::Toast::new(&format!("{prefix}: {err}")));
                    }
                }
            });
            tx
        });
        let _ = self.0.send(ConfigSaveMsg::Save(Box::new(config), on_error));
    }

    async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.0.send(ConfigSaveMsg::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}

struct App {
    api: Api,
    playback: PlaybackManager,
    config: StoredConfig,
    config_saver: ConfigSaver,
    toast: adw::ToastOverlay,
    stack: gtk::Stack,
    toolbar: adw::ToolbarView,
    header: adw::HeaderBar,
    switcher_bar: adw::ViewSwitcherBar,
    nav: adw::NavigationView,
    root_page: adw::NavigationPage,
    root_stack: adw::ViewStack,
    home_view: HomeView,
    libraries: Vec<crate::api::models::BaseItemDto>,
    library_views: HashMap<String, LibraryView>,
    nav_targets: HashMap<String, String>,
    login_page: LoginPage,
    selected_server: Option<String>,
    navigate: Navigate,
    play: Play,
    play_slot: TaskSlot,
    search_view: SearchView,
    search_page: adw::NavigationPage,
    nav_entries: Vec<NavEntry>,
    suppress_tab_notify: Rc<Cell<bool>>,
    cache_debounce: Option<glib::SourceId>,
    catalog_sync_slot: TaskSlot,
    sync_coalescer: SyncCoalescer,
    sync_debounce: Option<glib::SourceId>,
    home_dirty: bool,
    home_user_data_dirty: bool,
}

pub fn register_views(app: &adw::Application) {
    if let Some(window) = app.active_window() {
        window.present();
        return;
    }
    build_views(app);
}

fn build_views(app: &adw::Application) -> AppRef {
    let config = StoredConfig::load();
    let (api, events) = init_api(&config);
    let boot_generation = api.generation();

    // Overlap stored-token I/O, HTTP client / OS CA bundle initialization, and
    // auto-login validation on Tokio with GTK CSS/icon/window construction.
    let pending_auto_login = if let Some((server, account)) = auto_login_target(&config) {
        let rx = spawn_account_connect(api.clone(), &config, &server, &account);
        Some((server, account, rx))
    } else {
        let warm_api = api.clone();
        runtime().spawn(async move {
            warm_api.warm_http_client().await;
        });
        None
    };

    crate::ui::style::ensure_registered();
    gtk::Window::set_default_icon_name("com.nskier.plenka");
    crate::ui::card::set_editorial_mode(config.immersive_ui);
    crate::ui::cache::set_cache_size_mb(config.cache_size_mb);
    apply_theme(&config.theme);

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .default_width(1280)
        .default_height(800)
        .title("Plenka")
        .build();

    let toast = adw::ToastOverlay::new();
    window.set_content(Some(&toast));

    let (login_page, selected) = init_login_page(&api, &config);
    let home_view = init_home_view(&api, &config);
    let search_view = SearchView::new(api.clone(), config.immersive_ui);
    let search_page = adw::NavigationPage::builder()
        .title("Search")
        .child(&search_view.widget)
        .build();

    let shell = build_navigation_shell(&home_view, config.immersive_ui);
    let stack = gtk::Stack::new();
    stack.add_named(&login_page.widget, Some("login"));
    stack.add_named(&shell.main_widget, Some("main"));
    stack.set_visible_child_name("login");
    toast.set_child(Some(&stack));

    let app_ref = create_app(
        api.clone(),
        config,
        toast,
        stack,
        &shell,
        home_view,
        login_page,
        selected.map(|server| server.url),
        search_view,
        search_page,
    );

    let (playback, config_saver) = {
        let app = app_ref.borrow();
        (app.playback.clone(), app.config_saver.clone())
    };
    // Keep the controller alive with the window without creating an Rc cycle.
    let window_keep = Rc::new(RefCell::new(Some(app_ref.clone())));
    window.connect_destroy(move |_| {
        if let Some(rc) = window_keep.borrow().as_ref() {
            let mut app = rc.borrow_mut();
            app.catalog_sync_slot.cancel();
            if let Some(source) = app.cache_debounce.take() {
                source.remove();
                app.save_config_async(None);
            }
        }
        runtime().block_on(async {
            let _ = tokio::join!(
                tokio::time::timeout(Duration::from_secs(5), playback.stop()),
                tokio::time::timeout(Duration::from_secs(5), config_saver.flush()),
            );
        });
        window_keep.borrow_mut().take();
    });

    wire_window_actions(&app_ref, &window, &shell.menu_button);
    wire_app(&app_ref);
    wire_header_controls(&app_ref, &shell);

    spawn_event_loop(Rc::downgrade(&app_ref), events);
    runtime().spawn(async move {
        api.websocket_sync_loop().await;
    });
    if let Some((server, account, rx)) = pending_auto_login {
        let weak = Rc::downgrade(&app_ref);
        if let Ok(result) = rx.try_recv() {
            app_ref.borrow_mut().finish_account_connect(
                &weak,
                boot_generation,
                server,
                account,
                true,
                Ok(result),
            );
        } else {
            app_ref.borrow_mut().show_login("Reconnecting…");
            glib::spawn_future_local(async move {
                let result = rx.recv().await;
                if let Some(rc) = weak.upgrade() {
                    rc.borrow_mut().finish_account_connect(
                        &weak,
                        boot_generation,
                        server,
                        account,
                        true,
                        result,
                    );
                }
            });
        }
    }

    window.present();

    app_ref
}

fn auto_login_target(config: &StoredConfig) -> Option<(SavedServer, SavedAccount)> {
    let url = config.server_url.as_deref()?.trim_end_matches('/');
    let uid = config.user_id.as_deref()?;
    let server = config.servers.iter().find(|s| s.url == url)?.clone();
    let account = server.accounts.iter().find(|a| a.user_id == uid)?.clone();
    Some((server, account))
}

fn init_api(config: &StoredConfig) -> (Api, tokio::sync::mpsc::UnboundedReceiver<ApiEvent>) {
    let device_id = config.device_id();
    let base_url = config.server_url.clone().unwrap_or_default();
    let client = Client::new(&base_url, device_id);
    let (api, events) = Api::new(client);
    let mut seeded = api.snapshot();
    seeded.user_id = config.user_id.clone();
    seeded.server_id = config.server_id.clone();
    seeded.server_name = config.server_name.clone();
    api.set_session(seeded);
    (api, events)
}

fn init_login_page(api: &Api, config: &StoredConfig) -> (LoginPage, Option<SavedServer>) {
    let login_page = LoginPage::new(api.clone(), config.clone());
    let selected = config
        .servers
        .iter()
        .find(|server| {
            Some(server.url.as_str())
                == config
                    .server_url
                    .as_deref()
                    .map(|url| url.trim_end_matches('/'))
        })
        .cloned();
    if let Some(server) = &selected {
        login_page.show_accounts(server.clone());
    }
    (login_page, selected)
}

fn init_home_view(api: &Api, config: &StoredConfig) -> HomeView {
    let home_view = HomeView::new(api.clone(), config.immersive_ui);
    home_view.set_section_preferences(
        config.home_section_order.clone(),
        config.hidden_home_sections.clone(),
    );
    home_view.set_use_episode_images(config.use_episode_images);
    home_view
}

fn apply_shell_chrome(
    toolbar: &adw::ToolbarView,
    header: &adw::HeaderBar,
    switcher_bar: &adw::ViewSwitcherBar,
    editorial: bool,
) {
    toolbar.set_extend_content_to_top_edge(editorial);
    if editorial {
        toolbar.add_css_class("app-chrome-bars");
        header.add_css_class("app-floating-header");
        switcher_bar.add_css_class("app-bottom-bar");
    } else {
        toolbar.remove_css_class("app-chrome-bars");
        header.remove_css_class("app-floating-header");
        switcher_bar.remove_css_class("app-bottom-bar");
        crate::ui::style::set_chrome_palette(toolbar, None);
    }
}

fn build_navigation_shell(home_view: &HomeView, editorial: bool) -> NavigationShell {
    let root_stack = adw::ViewStack::new();
    root_stack.add_titled_with_icon(&home_view.widget, Some("home"), "Home", "go-home-symbolic");
    root_stack.set_visible_child_name("home");

    let nav = adw::NavigationView::new();
    let root_page = adw::NavigationPage::builder()
        .title("Home")
        .child(&root_stack)
        .build();
    nav.add(&root_page);

    let switcher = adw::ViewSwitcher::new();
    switcher.set_stack(Some(&root_stack));
    switcher.set_policy(adw::ViewSwitcherPolicy::Wide);

    let switcher_bar = adw::ViewSwitcherBar::new();
    switcher_bar.set_stack(Some(&root_stack));
    switcher_bar.set_reveal(false);
    {
        let bar_weak = switcher_bar.downgrade();
        switcher.connect_policy_notify(move |switcher| {
            if let Some(bar) = bar_weak.upgrade() {
                bar.set_reveal(switcher.policy() == adw::ViewSwitcherPolicy::Narrow);
            }
        });
    }

    attach_tab_pop_gesture(&switcher, &nav, &root_page);
    attach_tab_pop_gesture(&switcher_bar, &nav, &root_page);

    let (header, back_button, search_button, menu_button, resync_button) =
        build_header_bar(&switcher);

    let toolbar = adw::ToolbarView::new();
    toolbar.set_top_bar_style(adw::ToolbarStyle::Flat);
    toolbar.set_bottom_bar_style(adw::ToolbarStyle::Flat);
    apply_shell_chrome(&toolbar, &header, &switcher_bar, editorial);
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&nav));
    toolbar.add_bottom_bar(&switcher_bar);

    let responsive_main = adw::BreakpointBin::new();
    responsive_main.set_size_request(280, 1);
    responsive_main.set_child(Some(&toolbar));
    let narrow_main =
        adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 760px").unwrap());
    narrow_main.add_setter(
        &switcher,
        "policy",
        Some(&adw::ViewSwitcherPolicy::Narrow.to_value()),
    );
    narrow_main.add_setter(&switcher, "visible", Some(&false.to_value()));
    responsive_main.add_breakpoint(narrow_main);

    NavigationShell {
        toolbar,
        root_stack,
        nav,
        root_page,
        switcher,
        switcher_bar,
        header,
        back_button,
        search_button,
        menu_button,
        resync_button,
        main_widget: responsive_main.upcast(),
    }
}

fn attach_tab_pop_gesture(
    widget: &impl IsA<gtk::Widget>,
    nav: &adw::NavigationView,
    root_page: &adw::NavigationPage,
) {
    let gesture = gtk::GestureClick::new();
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let nav_weak = nav.downgrade();
    let root_weak = root_page.downgrade();
    gesture.connect_pressed(move |_, _, _, _| {
        if let (Some(nav), Some(root_page)) = (nav_weak.upgrade(), root_weak.upgrade()) {
            nav.pop_to_page(&root_page);
        }
    });
    widget.add_controller(gesture);
}

fn build_header_bar(
    switcher: &adw::ViewSwitcher,
) -> (
    adw::HeaderBar,
    gtk::Button,
    gtk::Button,
    gtk::MenuButton,
    gtk::Button,
) {
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(switcher));

    let back_button = gtk::Button::from_icon_name("go-previous-symbolic");
    back_button.set_tooltip_text(Some("Back"));
    header.pack_start(&back_button);

    let search_button = gtk::Button::from_icon_name("system-search-symbolic");
    search_button.set_tooltip_text(Some("Search"));
    header.pack_start(&search_button);

    let menu_button = gtk::MenuButton::new();
    menu_button.set_icon_name("open-menu-symbolic");
    menu_button.set_tooltip_text(Some("Application menu"));
    let menu = gio::Menu::new();
    menu.append(Some("Sign Out"), Some("win.sign-out"));
    let preferences_section = gio::Menu::new();
    preferences_section.append(Some("Preferences"), Some("win.preferences"));
    menu.append_section(None, &preferences_section);
    menu_button.set_menu_model(Some(&menu));
    header.pack_end(&menu_button);

    let resync_button = gtk::Button::from_icon_name("view-refresh-symbolic");
    resync_button.set_tooltip_text(Some("Resync content"));
    header.pack_end(&resync_button);

    (
        header,
        back_button,
        search_button,
        menu_button,
        resync_button,
    )
}

#[allow(clippy::too_many_arguments)]
fn create_app(
    api: Api,
    config: StoredConfig,
    toast: adw::ToastOverlay,
    stack: gtk::Stack,
    shell: &NavigationShell,
    home_view: HomeView,
    login_page: LoginPage,
    selected_server: Option<String>,
    search_view: SearchView,
    search_page: adw::NavigationPage,
) -> AppRef {
    let mut nav_targets = HashMap::new();
    nav_targets.insert("home".to_string(), "Home".to_string());

    let _ = &shell.switcher;

    Rc::new(RefCell::new(App {
        api,
        playback: PlaybackManager::new(),
        config,
        config_saver: ConfigSaver::new(),
        toast,
        stack,
        toolbar: shell.toolbar.clone(),
        header: shell.header.clone(),
        switcher_bar: shell.switcher_bar.clone(),
        nav: shell.nav.clone(),
        root_page: shell.root_page.clone(),
        root_stack: shell.root_stack.clone(),
        home_view,
        libraries: Vec::new(),
        library_views: HashMap::new(),
        nav_targets,
        login_page,
        selected_server,
        navigate: Rc::new(|_, _, _| {}),
        play: Rc::new(|_| {}),
        play_slot: TaskSlot::new(),
        search_view,
        search_page,
        nav_entries: Vec::new(),
        suppress_tab_notify: Rc::new(Cell::new(false)),
        cache_debounce: None,
        catalog_sync_slot: TaskSlot::new(),
        sync_coalescer: SyncCoalescer::new(),
        sync_debounce: None,
        home_dirty: false,
        home_user_data_dirty: false,
    }))
}

fn wire_window_actions(
    app: &AppRef,
    window: &adw::ApplicationWindow,
    menu_button: &gtk::MenuButton,
) {
    let actions = gio::SimpleActionGroup::new();

    let sign_out = gio::SimpleAction::new("sign-out", None);
    {
        let weak = Rc::downgrade(app);
        sign_out.connect_activate(move |_, _| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().logout();
            }
        });
    }
    actions.add_action(&sign_out);

    let preferences = gio::SimpleAction::new("preferences", None);
    {
        let weak = Rc::downgrade(app);
        let parent_weak = window.downgrade();
        preferences.connect_activate(move |_, _| {
            if let (Some(rc), Some(parent)) = (weak.upgrade(), parent_weak.upgrade()) {
                show_preferences(&rc, &parent);
            }
        });
    }
    actions.add_action(&preferences);

    menu_button.insert_action_group("win", Some(&actions));
}

fn wire_header_controls(app: &AppRef, shell: &NavigationShell) {
    {
        let weak = Rc::downgrade(app);
        shell.back_button.connect_clicked(move |_| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            rc.borrow().play_slot.cancel();
            let nav = rc.borrow().nav.clone();
            if !nav.pop() {
                rc.borrow_mut().open_accounts();
            }
        });
    }
    {
        let weak = Rc::downgrade(app);
        shell.search_button.connect_clicked(move |_| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().open_search();
            }
        });
    }
    {
        let weak = Rc::downgrade(app);
        shell.resync_button.connect_clicked(move |_| {
            if let Some(rc) = weak.upgrade() {
                let session = rc.borrow().api.snapshot();
                if let Some(scope) = CacheScope::from_session(&session) {
                    runtime().spawn(async move {
                        let _ = cache::with_store(move |s| s.mark_libraries_need_reconcile(&scope))
                            .await;
                    });
                }
                rc.borrow_mut().resync_all(&weak);
            }
        });
    }

    let nav_weak = shell.nav.downgrade();
    let back_weak = shell.back_button.downgrade();
    let update: Rc<dyn Fn()> = Rc::new(move || {
        if let (Some(nav), Some(back_button)) = (nav_weak.upgrade(), back_weak.upgrade()) {
            update_back_tooltip(&nav, &back_button);
        }
    });
    update();

    let update_pushed = update.clone();
    shell.nav.connect_pushed(move |_| update_pushed());

    let app_weak = Rc::downgrade(app);
    let update_popped = update.clone();
    shell.nav.connect_popped(move |_, page| {
        update_popped();
        let page = page.clone();
        let weak = app_weak.clone();
        glib::idle_add_local_once(move || {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().remove_nav_entry(&page);
            }
        });
    });

    let weak_visible = Rc::downgrade(app);
    shell.nav.connect_visible_page_notify(move |_| {
        update();
        schedule_chrome_palette_sync(&weak_visible);
    });

    {
        let weak = Rc::downgrade(app);
        shell
            .root_stack
            .connect_visible_child_name_notify(move |_| {
                schedule_chrome_palette_sync(&weak);
            });
    }

    {
        let weak = Rc::downgrade(app);
        attach_home_palette_listener(&app.borrow().home_view, &weak);
    }
}

fn attach_home_palette_listener(home_view: &HomeView, weak: &AppWeak) {
    if let Some(page) = home_view.palette_page() {
        let weak = weak.clone();
        page.connect_palette_changed(move |_| {
            schedule_chrome_palette_sync(&weak);
        });
    }
}

fn schedule_chrome_palette_sync(weak: &AppWeak) {
    let weak = weak.clone();
    glib::idle_add_local_once(move || {
        if let Some(rc) = weak.upgrade() {
            rc.borrow().sync_chrome_palette();
            rc.borrow_mut().flush_home_if_dirty(&weak);
        }
    });
}

fn spawn_event_loop(
    events_app: AppWeak,
    mut events: tokio::sync::mpsc::UnboundedReceiver<ApiEvent>,
) {
    glib::spawn_future_local(async move {
        while let Some(ev) = events.recv().await {
            let Some(rc) = events_app.upgrade() else {
                break;
            };
            let mut app = rc.borrow_mut();
            match ev {
                ApiEvent::AuthFailed(generation) => {
                    if app.api.generation() == generation && app.api.is_authenticated() {
                        app.logout();
                        app.show_login("Session expired. Please log in again.");
                    }
                }
                ApiEvent::ContentChanged {
                    generation,
                    item_ids,
                } => {
                    let (session, cur_gen) = app.api.snapshot_with_generation();
                    if cur_gen != generation || !session.is_authenticated() {
                        continue;
                    }
                    let api = app.api.clone();
                    if let Some(scope) = CacheScope::from_session(&session) {
                        runtime().spawn(async move {
                            if item_ids.is_empty() {
                                let _ = cache::with_store(move |s| {
                                    s.mark_libraries_need_reconcile(&scope)
                                })
                                .await;
                            } else {
                                cache::refresh_items_user_data(
                                    &api, &session, generation, &scope, item_ids,
                                )
                                .await;
                            }
                        });
                    }
                    let playing = app.playback.is_active_sync();
                    if app.sync_coalescer.push_content_changed(playing) {
                        app.schedule_sync_flush(&events_app);
                    }
                }
                ApiEvent::UserDataChanged { generation, items } => {
                    let (session, cur_gen) = app.api.snapshot_with_generation();
                    if cur_gen != generation || !session.is_authenticated() {
                        continue;
                    }
                    if let Some(scope) = CacheScope::from_session(&session) {
                        let api = app.api.clone();
                        let updates: Vec<_> = items
                            .iter()
                            .map(|u| (u.item_id.clone(), u.user_data.clone()))
                            .collect();
                        runtime().spawn(async move {
                            cache::apply_ws_user_data(&api, &session, generation, &scope, updates)
                                .await;
                        });
                    }
                    let playing = app.playback.is_active_sync();
                    if app
                        .sync_coalescer
                        .push_user_data(Instant::now(), items, playing)
                    {
                        app.schedule_sync_flush(&events_app);
                    }
                }
                ApiEvent::LibraryChanged { generation, delta } => {
                    let (session, cur_gen) = app.api.snapshot_with_generation();
                    if cur_gen != generation || !session.is_authenticated() {
                        continue;
                    }
                    if !delta.removed_ids.is_empty() {
                        if let Some(scope) = CacheScope::from_session(&session) {
                            let removed = delta.removed_ids.clone();
                            runtime().spawn(async move {
                                let _ =
                                    cache::with_store(move |s| s.remove_items(&scope, &removed))
                                        .await;
                            });
                        }
                    }
                    let playing = app.playback.is_active_sync();
                    if app.sync_coalescer.push_library_changed(delta, playing) {
                        app.schedule_sync_flush(&events_app);
                    }
                }
                ApiEvent::LocalUserDataChanged {
                    generation,
                    item_id,
                    user_data,
                } => {
                    let (session, cur_gen) = app.api.snapshot_with_generation();
                    if cur_gen != generation || !session.is_authenticated() {
                        continue;
                    }
                    if let Some(scope) = CacheScope::from_session(&session) {
                        let (id, ud) = (item_id.clone(), user_data.clone());
                        runtime().spawn(async move {
                            let _ = cache::with_store(move |s| {
                                s.apply_user_data_updates(&scope, &[(id, ud)])
                            })
                            .await;
                        });
                    }
                    app.sync_coalescer
                        .record_local_user_data(Instant::now(), &item_id, &user_data);
                    let updates = [UserDataChangeItem { item_id, user_data }];
                    app.apply_user_data_updates_in_place(&updates, false, true);
                    app.sync_home(&events_app, false, false);
                }
                ApiEvent::LocalContentChanged(generation) => {
                    if app.api.generation() != generation || !app.api.is_authenticated() {
                        continue;
                    }
                    app.sync_home(&events_app, false, false);
                }
                ApiEvent::WebSocketConnected => {}
            }
        }
    });
}

fn update_back_tooltip(navigation: &adw::NavigationView, back_button: &gtk::Button) {
    let tooltip = navigation
        .visible_page()
        .and_then(|page| navigation.previous_page(&page))
        .map(|page| format!("Back to {}", page.title()))
        .unwrap_or_else(|| "Back to Accounts".to_string());
    back_button.set_tooltip_text(Some(&tooltip));
}

impl App {
    fn save_config_async(&self, error_prefix: Option<&'static str>) {
        let toast = error_prefix.map(|prefix| (&self.toast, prefix));
        self.config_saver.save(self.config.clone(), toast);
    }

    fn navigate(&self) -> Navigate {
        self.navigate.clone()
    }

    fn play(&self) -> Play {
        self.play.clone()
    }

    fn set_root_tab(&self, name: &str) {
        let _guard = SuppressTabNotify::enter(&self.suppress_tab_notify);
        self.root_stack.set_visible_child_name(name);
    }

    fn remove_nav_entry(&mut self, page: &adw::NavigationPage) {
        self.play_slot.cancel();
        let before = self.nav_entries.len();
        self.nav_entries.retain(|entry| entry.page() != page);
        self.sync_chrome_palette();
        if self.nav_entries.len() < before {
            crate::ui::schedule_heap_trim();
        }
    }

    fn sync_chrome_palette(&self) {
        if !self.config.immersive_ui {
            crate::ui::style::set_chrome_palette(&self.toolbar, None);
            return;
        }
        let palette = self.nav.visible_page().and_then(|visible| {
            if visible == self.root_page {
                if self.root_stack.visible_child_name().as_deref() == Some("home") {
                    self.home_view
                        .palette_page()
                        .and_then(|p| p.current_palette())
                } else {
                    None
                }
            } else {
                self.nav_entries
                    .iter()
                    .find(|entry| entry.page() == &visible)
                    .and_then(|entry| match entry {
                        NavEntry::Detail { view, .. } => {
                            view.palette_page().and_then(|p| p.current_palette())
                        }
                        NavEntry::Series { view, .. } => {
                            view.palette_page().and_then(|p| p.current_palette())
                        }
                        NavEntry::Season { view, .. } => {
                            view.palette_page().and_then(|p| p.current_palette())
                        }
                        NavEntry::Folder { .. } => None,
                    })
            }
        });
        crate::ui::style::set_chrome_palette(&self.toolbar, palette);
    }

    fn watch_page_palette(
        &self,
        nav_page: &adw::NavigationPage,
        media_page: Option<&crate::ui::editorial::media_page::MediaPage>,
    ) {
        let Some(media_page) = media_page else {
            return;
        };
        let toolbar_weak = self.toolbar.downgrade();
        let nav_weak = self.nav.downgrade();
        let page_weak = nav_page.downgrade();
        media_page.connect_palette_changed(move |pal| {
            let (Some(toolbar), Some(nav), Some(page)) = (
                toolbar_weak.upgrade(),
                nav_weak.upgrade(),
                page_weak.upgrade(),
            ) else {
                return;
            };
            if nav.visible_page().as_ref() == Some(&page) {
                crate::ui::style::set_chrome_palette(&toolbar, pal);
            }
        });
    }

    fn show_login(&mut self, msg: &str) {
        self.stack.set_visible_child_name("login");
        self.login_page.set_status(msg);
        if !msg.is_empty() {
            let t = adw::Toast::new(msg);
            self.toast.add_toast(t);
        }
    }

    fn show_main(&mut self) {
        self.stack.set_visible_child_name("main");
    }

    fn is_home_visible(&self) -> bool {
        self.stack.visible_child_name().as_deref() == Some("main")
            && self.nav.visible_page().as_ref() == Some(&self.root_page)
            && self.root_stack.visible_child_name().as_deref() == Some("home")
    }

    fn flush_home_if_dirty(&mut self, self_weak: &AppWeak) {
        if !self.api.is_authenticated() || self.playback.is_active_sync() || !self.is_home_visible()
        {
            return;
        }
        if self.home_dirty {
            self.sync_home(self_weak, true, self.libraries.is_empty());
        } else if self.home_user_data_dirty {
            self.home_user_data_dirty = false;
            self.home_view.refresh_user_data_shelves();
        }
    }

    fn sync_home(&mut self, self_weak: &AppWeak, include_latest: bool, refresh_views: bool) {
        let visible = self.is_home_visible() && !self.playback.is_active_sync();
        if !include_latest {
            if visible {
                self.home_user_data_dirty = false;
                self.home_view.refresh_user_data_shelves();
            } else {
                self.home_user_data_dirty = true;
            }
            return;
        }
        self.home_dirty = !visible;
        if visible {
            self.home_user_data_dirty = false;
        }
        if refresh_views {
            if visible {
                self.home_view.refresh_user_data_shelves();
            }
            self.fetch_views_and_update(self_weak, visible, None);
        } else if visible {
            self.home_view
                .refresh_with_views(Some(self.libraries.clone()));
        }
    }

    fn cancel_sync_debounce(&mut self) {
        if let Some(source) = self.sync_debounce.take() {
            source.remove();
        }
    }

    fn schedule_sync_flush(&mut self, self_weak: &AppWeak) {
        self.cancel_sync_debounce();
        let generation = self.api.generation();
        let weak = self_weak.clone();
        self.sync_debounce = Some(glib::timeout_add_local_once(
            CONTENT_CHANGE_DEBOUNCE,
            move || {
                if let Some(rc) = weak.upgrade() {
                    let mut app = rc.borrow_mut();
                    app.sync_debounce = None;
                    if app.api.generation() == generation {
                        app.flush_pending_sync(&weak);
                    }
                }
            },
        ));
    }

    fn flush_pending_sync(&mut self, self_weak: &AppWeak) {
        if !self.api.is_authenticated() {
            return;
        }
        let Some(pending) = self.sync_coalescer.take_pending() else {
            return;
        };
        if self.playback.is_active_sync() {
            self.sync_coalescer.requeue_while_playing(pending);
            return;
        }
        if pending.full_refresh {
            if !pending.user_data.is_empty() {
                self.apply_user_data_updates_in_place(&pending.user_data, true, false);
            }
            self.refresh_content(self_weak, false, false);
            return;
        }
        let mut refreshed_visible_lib = false;
        if !pending.library.is_empty() {
            self.sync_home(self_weak, true, !pending.library.folder_ids.is_empty());
            refreshed_visible_lib = self.refresh_libraries_and_nav(Some(&pending.library), false);
        }
        if !pending.user_data.is_empty() {
            if pending.library.is_empty() {
                self.sync_home(self_weak, false, false);
            }
            self.apply_user_data_updates_in_place(&pending.user_data, true, !refreshed_visible_lib);
        }
    }

    fn apply_user_data_updates_in_place(
        &self,
        updates: &[UserDataChangeItem],
        refresh_series_on_root_match: bool,
        refresh_visible_library: bool,
    ) {
        let visible_page = self.nav.visible_page();
        let visible_root_lib = (visible_page.as_ref() == Some(&self.root_page))
            .then(|| self.root_stack.visible_child_name().map(|n| n.to_string()))
            .flatten();
        for (id, view) in &self.library_views {
            if visible_root_lib.as_deref() == Some(id.as_str()) {
                if refresh_visible_library {
                    if let Some(name) = self.nav_targets.get(id) {
                        view.refresh(id, name);
                    }
                }
            } else {
                view.invalidate();
            }
        }
        for entry in &self.nav_entries {
            match entry {
                NavEntry::Detail { view, .. } => view.apply_user_data_updates(updates),
                NavEntry::Series {
                    view,
                    item_id,
                    item_name,
                    ..
                } if view.apply_user_data_updates(updates) && refresh_series_on_root_match => {
                    view.refresh(item_id, item_name);
                }
                NavEntry::Folder {
                    page,
                    view,
                    item_id,
                    item_name,
                } => {
                    if visible_page.as_ref() == Some(page) {
                        if refresh_visible_library {
                            view.refresh(item_id, item_name);
                        }
                    } else {
                        view.invalidate();
                    }
                }
                _ => {}
            }
        }
    }

    fn refresh_after_login(&mut self, self_weak: &AppWeak, views: Option<Vec<BaseItemDto>>) {
        self.home_dirty = false;
        self.home_user_data_dirty = false;
        match views {
            Some(views) => {
                self.apply_libraries(views.clone());
                self.home_view.refresh_with_views(Some(views));
            }
            None => {
                self.home_view.refresh_user_data_shelves();
                self.fetch_views_and_update(self_weak, true, None);
            }
        }
    }

    fn resync_all(&mut self, self_weak: &AppWeak) {
        self.cancel_sync_debounce();
        self.sync_coalescer.clear();
        cache::invalidate_freshness();
        self.refresh_content(self_weak, true, true);
    }

    fn refresh_content(&mut self, self_weak: &AppWeak, refresh_views: bool, full_reconcile: bool) {
        cache::invalidate_freshness();
        self.sync_home(self_weak, true, refresh_views || self.libraries.is_empty());
        self.refresh_libraries_and_nav(None, full_reconcile);
    }

    fn refresh_libraries_and_nav(
        &mut self,
        delta: Option<&LibraryChangeDelta>,
        full_reconcile: bool,
    ) -> bool {
        let touches_folder =
            |id: &str| delta.is_none_or(|d| d.folder_ids.is_empty() || d.touches_folder(id));
        for (id, view) in &self.library_views {
            if touches_folder(id) {
                view.invalidate();
            }
        }
        for entry in &self.nav_entries {
            if let NavEntry::Folder { view, item_id, .. } = entry {
                if touches_folder(item_id) {
                    view.invalidate();
                }
            }
        }
        let Some(visible) = self.nav.visible_page() else {
            return false;
        };
        if visible == self.root_page {
            if let Some(id) = self.root_stack.visible_child_name().map(|n| n.to_string()) {
                if touches_folder(&id) {
                    if let (Some(name), Some(view)) = (
                        self.nav_targets.get(&id).cloned(),
                        self.library_views.get(&id),
                    ) {
                        if full_reconcile {
                            view.refresh_full(&id, &name);
                        } else {
                            view.refresh(&id, &name);
                        }
                        return true;
                    }
                }
            }
            return false;
        }
        let Some(entry) = self.nav_entries.iter().find(|e| e.page() == &visible) else {
            return false;
        };
        match entry {
            NavEntry::Detail {
                view,
                item_id,
                item_name,
                ..
            } if delta.is_none_or(|d| d.touches_item(item_id)) => {
                view.refresh(item_id, item_name);
            }
            NavEntry::Series {
                view,
                item_id,
                item_name,
                ..
            } => {
                view.refresh(item_id, item_name);
            }
            NavEntry::Season {
                view,
                item_id,
                item_name,
                ..
            } => view.refresh(item_id, item_name),
            NavEntry::Folder {
                view,
                item_id,
                item_name,
                ..
            } if touches_folder(item_id) => {
                if full_reconcile {
                    view.refresh_full(item_id, item_name);
                } else {
                    view.refresh(item_id, item_name);
                }
                return true;
            }
            _ => {}
        }
        false
    }

    fn fetch_views_and_update(
        &mut self,
        self_weak: &AppWeak,
        update_home_latest: bool,
        warm_auth: Option<(bool, SavedServer, String)>,
    ) {
        let api = self.api.clone();
        let (session, generation) = api.snapshot_with_generation();
        let weak = self_weak.clone();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let _ = tx.send(fetch_and_cache_views(&api, &session).await).await;
        });
        glib::spawn_future_local(async move {
            let (Ok(res), Some(rc)) = (rx.recv().await, weak.upgrade()) else {
                return;
            };
            let mut a = rc.borrow_mut();
            if a.api.generation() != generation {
                return;
            }
            match res {
                Ok(views) => {
                    a.apply_libraries(views.clone());
                    if update_home_latest {
                        a.home_view.refresh_latest_shelves(Some(views));
                    }
                }
                Err(err) if warm_auth.is_some() && is_auth_error(&err) => {
                    let (automatic, server, username) = warm_auth.unwrap();
                    a.disconnect_session();
                    a.prompt_relogin(automatic, server, username);
                }
                Err(_) if warm_auth.is_some() => a.toast.add_toast(adw::Toast::new(
                    "Could not reach server; showing cached content.",
                )),
                Err(_) => {}
            }
        });
    }

    fn apply_libraries(&mut self, views: Vec<BaseItemDto>) {
        let filtered: Vec<BaseItemDto> = views
            .into_iter()
            .filter(|v| v.is_video_library() && v.id.as_deref().is_some_and(|id| !id.is_empty()))
            .collect();
        let unchanged = !self.library_views.is_empty()
            && self
                .libraries
                .iter()
                .map(|l| (&l.id, &l.name, &l.collection_type))
                .eq(filtered
                    .iter()
                    .map(|l| (&l.id, &l.name, &l.collection_type)));
        if !unchanged {
            self.libraries = filtered;
            self.apply_library_preferences();
        }
        let visible_ids: Vec<String> = self
            .ordered_libraries()
            .into_iter()
            .filter_map(|lib| {
                let id = lib.id.filter(|id| !id.is_empty())?;
                (!self.config.hidden_libraries.iter().any(|h| h == &id)).then_some(id)
            })
            .collect();
        self.schedule_catalog_sync(visible_ids);
    }

    fn reset_topbar_libraries(&mut self) {
        self.catalog_sync_slot.cancel();
        let _guard = SuppressTabNotify::enter(&self.suppress_tab_notify);
        for view in self.library_views.values() {
            let widget: gtk::Widget = view.widget.clone().upcast();
            self.root_stack.remove(&widget);
        }
        self.library_views.clear();
        self.libraries.clear();
        self.nav_targets.clear();
        self.nav_targets
            .insert("home".to_string(), "Home".to_string());
        self.root_stack.set_visible_child_name("home");
    }

    fn reset_authenticated_views(&mut self) {
        self.catalog_sync_slot.cancel();
        self.home_view.clear();
        self.search_view.clear();
        self.nav_entries.clear();
        self.nav_to_root();
        self.reset_topbar_libraries();
        self.root_page.set_title("Home");
        crate::ui::schedule_heap_trim();
    }

    fn install_authenticated_session(
        &mut self,
        session: Session,
        username: String,
        persist_token: bool,
    ) {
        self.stop_playback();
        self.reset_authenticated_views();
        let previous_config = self.config.clone();
        self.config.server_url = Some(session.base_url.clone());
        self.config.server_name = session.server_name.clone();
        self.config.server_id = session.server_id.clone();
        self.config.username = Some(username);
        self.config.user_id = session.user_id.clone();
        self.config.device_id = Some(session.device_id.clone());
        self.config.remember_server(SavedServer {
            url: session.base_url.clone(),
            name: session
                .server_name
                .clone()
                .unwrap_or_else(|| session.base_url.clone()),
            id: session.server_id.clone(),
            accounts: vec![SavedAccount {
                username: self.config.username.clone().unwrap_or_default(),
                user_id: session.user_id.clone().unwrap_or_default(),
            }],
        });
        self.selected_server = Some(session.base_url.trim_end_matches('/').to_string());

        if persist_token {
            if let Some(token) = session.token.as_deref() {
                let config_for_token = self.config.clone();
                let token = token.to_string();
                let (tx, rx) = bounded(1);
                runtime().spawn_blocking(move || {
                    let res = config_for_token.store_token(&token, false);
                    let _ = tx.send_blocking(res);
                });
                let toast_weak = self.toast.downgrade();
                glib::spawn_future_local(async move {
                    if let Ok(Err(e)) = rx.recv().await {
                        if let Some(toast) = toast_weak.upgrade() {
                            toast.add_toast(adw::Toast::new(&format!("Token storage failed: {e}")));
                        }
                    }
                });
            }
        }
        if self.config != previous_config {
            self.save_config_async(Some("Config save failed"));
        }
        self.api.set_session(session);
    }

    fn nav_to_root(&mut self) {
        let had_entries = !self.nav_entries.is_empty();
        self.nav_entries.clear();
        let mut popped = false;
        while self.nav.pop() {
            popped = true;
        }
        if had_entries || popped {
            crate::ui::schedule_heap_trim();
        }
    }

    fn select_home(&mut self, self_weak: &AppWeak) {
        self.play_slot.cancel();
        self.set_root_tab("home");
        self.root_page.set_title("Home");
        self.nav_to_root();
        self.flush_home_if_dirty(self_weak);
    }

    fn open_search(&mut self) {
        self.play_slot.cancel();
        self.nav_to_root();
        self.nav.push(&self.search_page);
        self.search_view.focus();
    }

    fn ensure_library_page(&mut self, id: &str, name: &str, icon: &str) {
        self.nav_targets.insert(id.to_string(), name.to_string());
        if self.root_stack.child_by_name(id).is_some() {
            return;
        }
        if let Some(view) = self.library_views.get(id) {
            let widget = view.widget.clone();
            self.root_stack
                .add_titled_with_icon(&widget, Some(id), name, icon);
            return;
        }
        let view = LibraryView::new(self.api.clone(), self.config.immersive_ui);
        view.set_open_item(self.navigate());
        view.set_play_item(self.play());
        let widget = view.widget.clone();
        self.root_stack
            .add_titled_with_icon(&widget, Some(id), name, icon);
        self.library_views.insert(id.to_string(), view);
    }

    fn ordered_libraries(&self) -> Vec<crate::api::models::BaseItemDto> {
        crate::ui::order_by_saved(
            self.libraries.clone(),
            &self.config.library_order,
            |library, id| library.id.as_deref() == Some(id),
        )
    }

    fn apply_library_preferences(&mut self) {
        let _guard = SuppressTabNotify::enter(&self.suppress_tab_notify);
        let previous_tab = self
            .root_stack
            .visible_child_name()
            .map(|name| name.to_string());
        for view in self.library_views.values() {
            let widget: gtk::Widget = view.widget.clone().upcast();
            self.root_stack.remove(&widget);
        }
        for library in self.ordered_libraries() {
            let Some(id) = library.id.as_deref().filter(|id| !id.is_empty()) else {
                continue;
            };
            if self
                .config
                .hidden_libraries
                .iter()
                .any(|hidden| hidden == id)
            {
                continue;
            }
            let name = library.name.clone().unwrap_or_default();
            self.ensure_library_page(id, &name, crate::ui::library_icon(&library));
        }
        if let Some(prev) = previous_tab.filter(|tab| self.root_stack.child_by_name(tab).is_some())
        {
            self.root_stack.set_visible_child_name(&prev);
            let title = self
                .nav_targets
                .get(&prev)
                .cloned()
                .unwrap_or_else(|| "Home".to_string());
            self.root_page.set_title(&title);
        } else {
            self.root_stack.set_visible_child_name("home");
            self.root_page.set_title("Home");
        }
    }

    fn set_library_preferences(&mut self, order: Vec<String>, hidden: Vec<String>) {
        self.config.library_order = order;
        self.config.hidden_libraries = hidden;
        self.save_config_async(Some("Preferences save failed"));
        self.apply_library_preferences();
    }

    fn set_home_preferences(&mut self, order: Vec<String>, hidden: Vec<String>) {
        self.config.home_section_order = order.clone();
        self.config.hidden_home_sections = hidden.clone();
        self.save_config_async(Some("Preferences save failed"));
        self.home_view.set_section_preferences(order, hidden);
    }

    fn set_cache_size(&mut self, size_mb: u32, self_weak: &AppWeak) {
        self.config.cache_size_mb = size_mb;
        crate::ui::cache::set_cache_size_mb(size_mb);
        crate::ui::cache::schedule_cache_eviction(size_mb);
        if let Some(source) = self.cache_debounce.take() {
            source.remove();
        }
        let weak = self_weak.clone();
        let source = glib::timeout_add_local_once(Duration::from_millis(400), move || {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            let (config, saver) = {
                let mut app = rc.borrow_mut();
                app.cache_debounce = None;
                (app.config.clone(), app.config_saver.clone())
            };
            saver.save(config, None);
        });
        self.cache_debounce = Some(source);
    }

    fn set_theme(&mut self, theme: String) {
        self.config.theme = theme.clone();
        self.save_config_async(None);
        apply_theme(&theme);
    }

    fn set_use_episode_images(&mut self, enabled: bool) {
        self.config.use_episode_images = enabled;
        self.save_config_async(None);
        self.home_view.set_use_episode_images(enabled);
        self.home_view.refresh_user_data_shelves();
    }

    fn set_play_whole_series(&mut self, enabled: bool) {
        self.config.play_whole_series = enabled;
        self.save_config_async(None);
        for entry in &self.nav_entries {
            if let NavEntry::Detail { view, .. } = entry {
                view.set_play_whole_series(enabled);
            }
        }
    }

    fn set_immersive_ui(&mut self, enabled: bool, self_weak: &AppWeak) {
        if self.config.immersive_ui == enabled {
            return;
        }
        self.config.immersive_ui = enabled;
        self.save_config_async(Some("Preferences save failed"));
        crate::ui::card::set_editorial_mode(enabled);
        apply_shell_chrome(&self.toolbar, &self.header, &self.switcher_bar, enabled);

        let active_tab = self
            .root_stack
            .visible_child_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| "home".to_string());
        let was_search = self.nav.visible_page().as_ref() == Some(&self.search_page);
        let open_pages: Vec<(&'static str, String, String)> = self
            .nav_entries
            .iter()
            .map(|entry| match entry {
                NavEntry::Detail {
                    item_id, item_name, ..
                } => ("Movie", item_id.clone(), item_name.clone()),
                NavEntry::Series {
                    item_id, item_name, ..
                } => ("Series", item_id.clone(), item_name.clone()),
                NavEntry::Season {
                    item_id, item_name, ..
                } => ("Season", item_id.clone(), item_name.clone()),
                NavEntry::Folder {
                    item_id, item_name, ..
                } => ("Folder", item_id.clone(), item_name.clone()),
            })
            .collect();

        {
            let _guard = SuppressTabNotify::enter(&self.suppress_tab_notify);
            for view in self.library_views.values() {
                let widget: gtk::Widget = view.widget.clone().upcast();
                self.root_stack.remove(&widget);
            }
            self.library_views.clear();

            let old_home: gtk::Widget = self.home_view.widget.clone().upcast();
            self.root_stack.remove(&old_home);

            let new_home = init_home_view(&self.api, &self.config);
            new_home.set_open_item(self.navigate());
            new_home.set_play_item(self.play());
            attach_home_palette_listener(&new_home, self_weak);
            self.root_stack.add_titled_with_icon(
                &new_home.widget,
                Some("home"),
                "Home",
                "go-home-symbolic",
            );
            self.home_view = new_home;
        }

        let new_search = SearchView::new(self.api.clone(), enabled);
        new_search.set_open_item(self.navigate());
        new_search.set_play_item(self.play());
        self.search_page.set_child(Some(&new_search.widget));
        self.search_view = new_search;

        self.apply_library_preferences();

        {
            let _guard = SuppressTabNotify::enter(&self.suppress_tab_notify);
            if active_tab != "home" && self.root_stack.child_by_name(&active_tab).is_some() {
                let title = self
                    .nav_targets
                    .get(&active_tab)
                    .cloned()
                    .unwrap_or_else(|| "Library".to_string());
                self.root_stack.set_visible_child_name(&active_tab);
                self.root_page.set_title(&title);
                if self.api.is_authenticated() {
                    if let Some(view) = self.library_views.get(&active_tab) {
                        view.load(&active_tab, &title);
                    }
                }
            } else {
                self.root_stack.set_visible_child_name("home");
                self.root_page.set_title("Home");
            }
        }

        if self.api.is_authenticated() {
            let views = (!self.libraries.is_empty()).then(|| self.libraries.clone());
            self.home_view.refresh_with_views(views);
        }

        self.nav_to_root();
        if was_search {
            self.nav.push(&self.search_page);
        } else {
            for (kind, id, name) in open_pages {
                self.open_item(&id, &name, kind);
            }
        }
        schedule_chrome_palette_sync(self_weak);
        crate::ui::schedule_heap_trim();
    }

    fn select_library(&mut self, id: &str, name: &str) {
        self.play_slot.cancel();
        self.ensure_library_page(id, name, "inode-directory-symbolic");
        if let Some(view) = self.library_views.get(id) {
            view.load(id, name);
        }
        self.set_root_tab(id);
        self.root_page.set_title(name);
        self.nav_to_root();
    }

    fn play_item(&mut self, item: BaseItemDto) {
        let Some(item_id) = item.id.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        let item_type = item.item_type();
        if matches!(item_type, "CollectionFolder" | "Folder" | "BoxSet") {
            let name = item.name.clone().unwrap_or_default();
            self.open_item(&item_id, &name, item_type);
            return;
        }

        let request = PlaybackRequest {
            item_id,
            item: Some(item),
            auto_resume: true,
            play_whole_series: self.config.play_whole_series,
            ..Default::default()
        };
        let playback = self.playback.clone();
        let toast_weak = self.toast.downgrade();
        self.play_slot.spawn_with(
            &self.api,
            move |api, session, generation| async move {
                if api.generation() != generation {
                    return Ok(());
                }
                let prepared =
                    playback::prepare_item_playback_with(&api, &session, generation, request)
                        .await?;
                if api.generation() != generation {
                    return Ok(());
                }
                playback
                    .play_prepared_with(&api, session, generation, prepared)
                    .await
            },
            move |_, result| {
                if let Err(err) = result {
                    eprintln!("direct card playback error: {err:#}");
                    if let Some(toast) = toast_weak.upgrade() {
                        toast.add_toast(adw::Toast::new(&format!("{err:#}")));
                    }
                }
            },
        );
    }

    fn episode_seed_from_open_series(&self, episode_id: &str) -> DetailSeed {
        self.nav_entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                NavEntry::Series { view, .. } => view.episode_seed(episode_id),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn open_item(&mut self, id: &str, name: &str, item_type: &str) {
        self.play_slot.cancel();
        if item_type == "Episode" {
            let seed = self.episode_seed_from_open_series(id);
            let play_whole_series = self.config.play_whole_series;
            if let Some(visible) = self.nav.visible_page() {
                if let Some(NavEntry::Detail {
                    page,
                    view,
                    item_id,
                    item_name,
                }) = self
                    .nav_entries
                    .iter_mut()
                    .find(|entry| entry.page() == &visible)
                {
                    page.set_title(name);
                    view.set_play_whole_series(play_whole_series);
                    view.load_with_seed(id, name, false, seed);
                    *item_id = id.to_string();
                    *item_name = name.to_string();
                    return;
                }
            }
        }

        let editorial = self.config.immersive_ui;
        match item_type {
            "Series" => {
                let view = SeriesView::new(self.api.clone(), editorial);
                view.set_open_item(self.navigate());
                view.set_play_item(self.play());
                let page = adw::NavigationPage::builder()
                    .title(name)
                    .child(&view.widget)
                    .build();
                self.watch_page_palette(&page, view.palette_page());
                self.nav.push(&page);
                view.load(id, name);
                self.nav_entries.push(NavEntry::Series {
                    page,
                    view,
                    item_id: id.to_string(),
                    item_name: name.to_string(),
                });
                self.sync_chrome_palette();
            }
            "Season" => {
                let view = SeasonView::new(self.api.clone(), editorial);
                view.set_open_item(self.navigate());
                let page = adw::NavigationPage::builder()
                    .title(name)
                    .child(&view.widget)
                    .build();
                self.watch_page_palette(&page, view.palette_page());
                self.nav.push(&page);
                view.load(id, name);
                self.nav_entries.push(NavEntry::Season {
                    page,
                    view,
                    item_id: id.to_string(),
                    item_name: name.to_string(),
                });
                self.sync_chrome_palette();
            }
            "CollectionFolder" => {
                self.select_library(id, name);
            }
            "Folder" | "BoxSet" => {
                let view = LibraryView::new(self.api.clone(), editorial);
                view.set_open_item(self.navigate());
                view.set_play_item(self.play());
                let page = adw::NavigationPage::builder()
                    .title(name)
                    .child(&view.widget)
                    .build();
                self.nav.push(&page);
                view.load(id, name);
                self.nav_entries.push(NavEntry::Folder {
                    page,
                    view,
                    item_id: id.to_string(),
                    item_name: name.to_string(),
                });
            }
            _ => {
                let seed = if item_type == "Episode" {
                    self.episode_seed_from_open_series(id)
                } else {
                    DetailSeed::default()
                };
                let view = DetailView::new(self.api.clone(), self.playback.clone(), editorial);
                view.set_open_item(self.navigate());
                view.set_play_item(self.play());
                view.set_play_whole_series(self.config.play_whole_series);
                let toast_weak = self.toast.downgrade();
                view.set_error_sink(move |msg| {
                    if let Some(toast) = toast_weak.upgrade() {
                        toast.add_toast(adw::Toast::new(&msg));
                    }
                });
                let page = adw::NavigationPage::builder()
                    .title(name)
                    .child(&view.widget)
                    .build();
                self.watch_page_palette(&page, view.palette_page());
                self.nav.push(&page);
                view.load_with_seed(id, name, false, seed);
                self.nav_entries.push(NavEntry::Detail {
                    page,
                    view,
                    item_id: id.to_string(),
                    item_name: name.to_string(),
                });
                self.sync_chrome_palette();
            }
        }
    }

    fn stop_playback(&self) {
        self.play_slot.cancel();
        let playback = self.playback.clone();
        runtime().spawn(async move {
            playback.stop().await;
        });
    }

    fn logout(&mut self) {
        self.stop_playback();
        let config_for_clear = self.config.clone();
        runtime().spawn_blocking(move || {
            config_for_clear.clear_token(false);
        });
        self.config.username = None;
        self.config.user_id = None;
        self.save_config_async(None);
        self.open_accounts();
    }

    fn disconnect_session(&mut self) {
        self.stop_playback();
        self.cancel_sync_debounce();
        self.sync_coalescer.clear();
        self.home_dirty = false;
        self.home_user_data_dirty = false;
        let mut session = self.api.snapshot();
        session.token = None;
        session.user_id = None;
        self.api.set_session(session);
        self.reset_authenticated_views();
    }

    fn selected_server(&self) -> Option<SavedServer> {
        self.config
            .servers
            .iter()
            .find(|server| Some(&server.url) == self.selected_server.as_ref())
            .cloned()
    }

    fn open_accounts(&mut self) {
        self.disconnect_session();
        if let Some(server) = self.selected_server() {
            self.login_page.show_accounts(server);
        } else {
            self.login_page.show_servers(&self.config);
        }
        self.show_login("");
    }

    fn open_servers(&mut self) {
        self.disconnect_session();
        self.selected_server = None;
        self.login_page.show_servers(&self.config);
        self.show_login("");
    }

    fn schedule_catalog_sync(&self, library_ids: Vec<String>) {
        if library_ids.is_empty() {
            self.catalog_sync_slot.cancel();
            return;
        }
        let playback = self.playback.clone();
        self.catalog_sync_slot.spawn_with(
            &self.api,
            move |api, session, generation| async move {
                cache::sync_catalog_background(
                    &api,
                    &session,
                    generation,
                    &library_ids,
                    move || playback.is_active_sync(),
                )
                .await;
            },
            |_, _| {},
        );
    }

    fn connect_account(&mut self, self_weak: &AppWeak, account: SavedAccount) {
        let Some(server) = self.selected_server() else {
            return;
        };
        self.disconnect_session();
        let generation = self.api.generation();
        self.show_login("Reconnecting…");
        let rx = spawn_account_connect(self.api.clone(), &self.config, &server, &account);
        let weak = self_weak.clone();
        glib::spawn_future_local(async move {
            let result = rx.recv().await;
            let Some(rc) = weak.upgrade() else {
                return;
            };
            rc.borrow_mut()
                .finish_account_connect(&weak, generation, server, account, false, result);
        });
    }

    fn finish_account_connect(
        &mut self,
        weak: &AppWeak,
        generation: u64,
        server: SavedServer,
        account: SavedAccount,
        automatic: bool,
        result: Result<ConnectResult, async_channel::RecvError>,
    ) {
        if self.api.generation() != generation {
            return;
        }
        match result {
            Ok(Ok(Some(ConnectOutcome::Cold {
                session,
                views,
                origin,
            }))) => {
                self.install_authenticated_session(
                    session,
                    account.username,
                    origin == crate::config::TokenOrigin::NeedsPersist,
                );
                self.refresh_after_login(weak, Some(views));
                self.show_main();
            }
            Ok(Ok(Some(ConnectOutcome::Warm {
                session,
                views,
                origin,
            }))) => {
                let username = account.username.clone();
                self.install_authenticated_session(
                    session,
                    username.clone(),
                    origin == crate::config::TokenOrigin::NeedsPersist,
                );
                self.apply_libraries(views);
                self.show_main();
                self.home_view.refresh_user_data_shelves();
                self.fetch_views_and_update(weak, true, Some((automatic, server, username)));
            }
            Ok(Ok(None)) => {
                self.show_login("Select an account to sign in.");
                if !automatic {
                    self.login_page.add_account(server, Some(account.username));
                }
            }
            Ok(Err(error)) if is_auth_error(&error) => {
                self.prompt_relogin(automatic, server, account.username);
            }
            Ok(Err(_)) => {
                self.show_login(
                    "Could not reconnect. Check the server connection, then select the account to retry.",
                );
            }
            Err(_) => {
                self.show_login("Connection task ended unexpectedly. Select an account to retry.")
            }
        }
    }

    fn prompt_relogin(&mut self, automatic: bool, server: SavedServer, username: String) {
        self.show_login("This account needs to sign in again.");
        if !automatic {
            self.login_page.add_account(server, Some(username));
        }
    }
}

enum ConnectOutcome {
    Cold {
        session: Session,
        views: Vec<BaseItemDto>,
        origin: crate::config::TokenOrigin,
    },
    Warm {
        session: Session,
        views: Vec<BaseItemDto>,
        origin: crate::config::TokenOrigin,
    },
}

type ConnectResult = anyhow::Result<Option<ConnectOutcome>>;

async fn fetch_and_cache_views(api: &Api, session: &Session) -> anyhow::Result<Vec<BaseItemDto>> {
    let views = api.views_with(session).await?;
    if let Some(scope) = CacheScope::from_session(session) {
        let to_save = views.clone();
        let _ = cache::with_store(move |s| s.save_bundle(&scope, &[], &[("home:views", &to_save)]))
            .await;
    }
    Ok(views)
}

fn is_auth_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|c| c.downcast_ref::<reqwest::Error>())
        .any(|c| {
            matches!(
                c.status(),
                Some(reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN)
            )
        })
}

fn spawn_account_connect(
    api: Api,
    config: &StoredConfig,
    server: &SavedServer,
    account: &SavedAccount,
) -> async_channel::Receiver<ConnectResult> {
    let account_config = config.account_config(server, account);
    let mut candidate = Session {
        base_url: server.url.clone(),
        server_name: Some(server.name.clone()),
        server_id: server.id.clone(),
        user_id: Some(account.user_id.clone()),
        token: None,
        device_id: config.device_id(),
    };
    let (tx, rx) = bounded(1);
    runtime().spawn(async move {
        let result = async {
            let token_task =
                tokio::task::spawn_blocking(move || account_config.load_token_with_origin(false));
            let (token_res, ()) = tokio::join!(token_task, api.warm_http_client());
            let Some((token, origin)) = token_res? else {
                return Ok(None);
            };
            candidate.token = Some(token);
            let cached_views = match CacheScope::from_session(&candidate) {
                Some(scope) => cache::with_store(move |s| s.get_collection(&scope, "home:views"))
                    .await
                    .flatten()
                    .map(|snap| snap.items)
                    .filter(|views| !views.is_empty()),
                None => None,
            };
            if let Some(views) = cached_views {
                Ok(Some(ConnectOutcome::Warm {
                    session: candidate,
                    views,
                    origin,
                }))
            } else {
                let views = fetch_and_cache_views(&api, &candidate).await?;
                Ok(Some(ConnectOutcome::Cold {
                    session: candidate,
                    views,
                    origin,
                }))
            }
        }
        .await;
        let _ = tx.send(result).await;
    });
    rx
}

fn apply_theme(theme: &str) {
    let scheme = match theme {
        "light" => adw::ColorScheme::ForceLight,
        "dark" => adw::ColorScheme::ForceDark,
        _ => adw::ColorScheme::Default,
    };
    adw::StyleManager::default().set_color_scheme(scheme);
}

fn show_preferences(app: &AppRef, parent: &adw::ApplicationWindow) {
    let (libraries, config) = {
        let app = app.borrow();
        (app.libraries.clone(), app.config.clone())
    };
    let library_entries = build_library_preference_entries(&libraries, &config);
    let home_entries = build_home_preference_entries(&libraries, &config);
    let dialog =
        build_preferences_dialog(Rc::downgrade(app), &config, library_entries, home_entries);
    dialog.present(Some(parent));
}

fn build_library_preference_entries(
    libraries: &[crate::api::models::BaseItemDto],
    config: &StoredConfig,
) -> Vec<preferences::PreferenceEntry> {
    let entries = libraries
        .iter()
        .filter_map(|library| {
            let id = library.id.clone().filter(|id| !id.is_empty())?;
            Some(preferences::PreferenceEntry {
                id,
                name: library.name.clone().unwrap_or_default(),
                icon: crate::ui::library_icon(library).to_string(),
                visible: true,
            })
        })
        .collect();
    ordered_preference_entries(entries, &config.library_order, &config.hidden_libraries)
}

fn build_home_preference_entries(
    libraries: &[crate::api::models::BaseItemDto],
    config: &StoredConfig,
) -> Vec<preferences::PreferenceEntry> {
    let mut home_entries = vec![
        preferences::PreferenceEntry {
            id: home::CONTINUE_SECTION.to_string(),
            name: "Continue Watching".to_string(),
            icon: "media-playback-start-symbolic".to_string(),
            visible: true,
        },
        preferences::PreferenceEntry {
            id: home::NEXT_SECTION.to_string(),
            name: "Next Up".to_string(),
            icon: "go-next-symbolic".to_string(),
            visible: true,
        },
    ];
    home_entries.extend(
        libraries
            .iter()
            .filter(|library| {
                matches!(
                    library
                        .collection_type
                        .as_deref()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "movies" | "tvshows"
                )
            })
            .filter_map(|library| {
                let id = library.id.clone().filter(|id| !id.is_empty())?;
                Some(preferences::PreferenceEntry {
                    id: format!("latest:{id}"),
                    name: format!("Latest {}", library.name.as_deref().unwrap_or_default()),
                    icon: crate::ui::library_icon(library).to_string(),
                    visible: true,
                })
            }),
    );
    ordered_preference_entries(
        home_entries,
        &config.home_section_order,
        &config.hidden_home_sections,
    )
}

fn build_preferences_dialog(
    weak: AppWeak,
    config: &StoredConfig,
    library_entries: Vec<preferences::PreferenceEntry>,
    home_entries: Vec<preferences::PreferenceEntry>,
) -> adw::PreferencesDialog {
    let libraries_changed: preferences::PreferencesChanged = {
        let weak = weak.clone();
        Rc::new(move |order, hidden| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().set_library_preferences(order, hidden);
            }
        })
    };
    let home_changed: preferences::PreferencesChanged = {
        let weak = weak.clone();
        Rc::new(move |order, hidden| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().set_home_preferences(order, hidden);
            }
        })
    };
    let cache_changed: Rc<dyn Fn(u32)> = {
        let weak = weak.clone();
        Rc::new(move |size_mb| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().set_cache_size(size_mb, &weak);
            }
        })
    };
    let theme_changed: Rc<dyn Fn(String)> = {
        let weak = weak.clone();
        Rc::new(move |theme| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().set_theme(theme);
            }
        })
    };
    let immersive_ui_changed: Rc<dyn Fn(bool)> = {
        let weak = weak.clone();
        Rc::new(move |enabled| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().set_immersive_ui(enabled, &weak);
            }
        })
    };
    let episode_images_changed: Rc<dyn Fn(bool)> = {
        let weak = weak.clone();
        Rc::new(move |enabled| {
            if let Some(rc) = weak.upgrade() {
                rc.borrow_mut().set_use_episode_images(enabled);
            }
        })
    };
    let playlist_scope_changed: Rc<dyn Fn(bool)> = Rc::new(move |enabled| {
        if let Some(rc) = weak.upgrade() {
            rc.borrow_mut().set_play_whole_series(enabled);
        }
    });

    let dialog = adw::PreferencesDialog::new();
    dialog.set_title("Preferences");
    dialog.add(&preferences::general_page_with(
        config.cache_size_mb,
        &config.theme,
        config.immersive_ui,
        config.use_episode_images,
        config.play_whole_series,
        preferences::GeneralPreferencesCallbacks {
            cache_changed,
            theme_changed,
            immersive_ui_changed,
            episode_images_changed,
            playlist_scope_changed,
        },
    ));
    dialog.add(&preferences::reorder_page(
        "Libraries",
        "Choose which libraries appear in the top bar and drag them to reorder.",
        "view-list-symbolic",
        library_entries,
        libraries_changed,
        "Show in top bar",
    ));
    dialog.add(&preferences::reorder_page(
        "Home",
        "Choose which Home sections appear and drag them to reorder.",
        "go-home-symbolic",
        home_entries,
        home_changed,
        "Show on Home",
    ));
    dialog
}

fn ordered_preference_entries(
    mut remaining: Vec<preferences::PreferenceEntry>,
    order: &[String],
    hidden: &[String],
) -> Vec<preferences::PreferenceEntry> {
    for entry in &mut remaining {
        entry.visible = !hidden.iter().any(|id| id == &entry.id);
    }
    crate::ui::order_by_saved(remaining, order, |entry, id| entry.id == id)
}

/// Wire callbacks that need the fully-constructed `App`.
fn wire_app(app: &AppRef) {
    {
        let mut a = app.borrow_mut();
        let root_navigate: Navigate = {
            let weak = Rc::downgrade(app);
            Rc::new(move |id: String, name: String, t: String| {
                if let Some(rc) = weak.upgrade() {
                    rc.borrow_mut().open_item(&id, &name, &t);
                }
            })
        };
        a.navigate = root_navigate.clone();
        a.home_view.set_open_item(root_navigate);

        let play: Play = {
            let weak = Rc::downgrade(app);
            Rc::new(move |item| {
                if let Some(rc) = weak.upgrade() {
                    rc.borrow_mut().play_item(item);
                }
            })
        };
        a.play = play.clone();
        a.home_view.set_play_item(play);
        a.search_view.set_open_item(a.navigate());
        a.search_view.set_play_item(a.play());

        let weak = Rc::downgrade(app);
        let suppress_tab_notify = a.suppress_tab_notify.clone();
        a.root_stack
            .connect_notify_local(Some("visible-child-name"), move |stack, _| {
                if suppress_tab_notify.get() {
                    return;
                }
                let Some(rc) = weak.upgrade() else {
                    return;
                };
                let Some(name) = stack.visible_child_name().map(|name| name.to_string()) else {
                    return;
                };
                if name == "home" {
                    rc.borrow_mut().select_home(&weak);
                } else {
                    let target = rc.borrow().nav_targets.get(&name).cloned();
                    if let Some(title) = target {
                        rc.borrow_mut().select_library(&name, &title);
                    }
                }
            });
    }

    {
        let weak = Rc::downgrade(app);
        let a = app.borrow();
        a.login_page.set_on_action(move |action| {
            let Some(rc) = weak.upgrade() else {
                return;
            };
            let mut a = rc.borrow_mut();
            match action {
                LoginAction::Servers => a.open_servers(),
                LoginAction::AddServer => {
                    a.disconnect_session();
                    a.login_page.add_server();
                }
                LoginAction::AddAccount => {
                    a.disconnect_session();
                    if let Some(server) = a.selected_server() {
                        a.login_page.add_account(server, None);
                    }
                }
                LoginAction::ServerSelected(url) => {
                    a.selected_server = Some(url);
                    a.open_accounts();
                }
                LoginAction::ServerAdded(server) => {
                    let url = server.url.clone();
                    a.config.remember_server(server);
                    a.save_config_async(Some("Server save failed"));
                    a.selected_server = Some(url);
                    a.open_accounts();
                }
                LoginAction::AccountSelected(account) => a.connect_account(&weak, account),
                LoginAction::Connected(session, username) => {
                    a.install_authenticated_session(session, username, true);
                    a.refresh_after_login(&weak, None);
                    a.show_main();
                }
            }
        });
    }
}

#[cfg(test)]
mod config_saver_tests {
    use super::*;

    #[test]
    fn config_saver_persists_latest_snapshot_off_calling_thread_in_order() {
        let _env = crate::ui::cache::test_support::TestCacheEnv::new("config-saver");
        let saver = ConfigSaver::new();
        for i in 1..=20u32 {
            let cfg = StoredConfig {
                cache_size_mb: i * 16,
                theme: if i == 20 { "dark" } else { "light" }.into(),
                ..StoredConfig::default()
            };
            saver.save(cfg, None);
        }
        runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(5), saver.flush())
                .await
                .expect("config saver flush timed out");
        });
        let loaded = StoredConfig::load();
        assert_eq!(loaded.cache_size_mb, 320);
        assert_eq!(loaded.theme, "dark");
    }
}

#[cfg(test)]
mod ui_mode_tests {
    use super::*;

    fn settle() {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn toggling_immersive_ui_switches_chrome_and_active_views_live() {
        if std::env::var_os("JELLYFIN_UI_MODE_CHILD").is_none() {
            let root =
                std::env::temp_dir().join(format!("jellyfin-ui-mode-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir(&root).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ui::app::ui_mode_tests::toggling_immersive_ui_switches_chrome_and_active_views_live",
                    "--ignored",
                    "--nocapture",
                ])
                .env("JELLYFIN_UI_MODE_CHILD", "1")
                .env("XDG_CONFIG_HOME", &root)
                .env("XDG_CACHE_HOME", &root)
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

        adw::init().unwrap();
        let app = adw::Application::builder()
            .application_id("org.example.plenka.ui_mode_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let app_ref = build_views(&app);
        let weak = Rc::downgrade(&app_ref);
        settle();

        {
            let a = app_ref.borrow();
            assert!(
                !a.config.immersive_ui,
                "clean canvas UI must be the default"
            );
            assert!(!a.toolbar.is_extend_content_to_top_edge());
            assert!(!a.toolbar.has_css_class("app-chrome-bars"));
            assert!(a.home_view.palette_page().is_none());
        }

        // Open a movie detail page in default Clean Canvas mode, then toggle Editorial UI ON live.
        app_ref.borrow_mut().open_item("movie-1", "Dune", "Movie");
        settle();
        {
            let a = app_ref.borrow();
            assert_eq!(a.nav_entries.len(), 1);
            match &a.nav_entries[0] {
                NavEntry::Detail { view, .. } => assert!(view.palette_page().is_none()),
                _ => panic!("expected Detail nav entry"),
            }
        }

        app_ref.borrow_mut().set_immersive_ui(true, &weak);
        settle();
        {
            let a = app_ref.borrow();
            assert!(a.config.immersive_ui);
            assert!(a.toolbar.is_extend_content_to_top_edge());
            assert!(a.toolbar.has_css_class("app-chrome-bars"));
            assert!(a.header.has_css_class("app-floating-header"));
            assert!(a.home_view.palette_page().is_some());
            assert_eq!(a.nav_entries.len(), 1);
            match &a.nav_entries[0] {
                NavEntry::Detail { view, item_id, .. } => {
                    assert_eq!(item_id, "movie-1");
                    assert!(
                        view.palette_page().is_some(),
                        "open detail page should rebuild into Editorial UI live"
                    );
                }
                _ => panic!("expected Detail nav entry after switch"),
            }
        }

        // Toggle back OFF to Clean Canvas live.
        app_ref.borrow_mut().set_immersive_ui(false, &weak);
        settle();
        {
            let a = app_ref.borrow();
            assert!(!a.config.immersive_ui);
            assert!(!a.toolbar.is_extend_content_to_top_edge());
            assert!(!a.toolbar.has_css_class("app-chrome-bars"));
            assert!(!a.header.has_css_class("app-floating-header"));
            assert!(a.home_view.palette_page().is_none());
            assert_eq!(a.nav_entries.len(), 1);
            match &a.nav_entries[0] {
                NavEntry::Detail { view, .. } => assert!(view.palette_page().is_none()),
                _ => panic!("expected Detail nav entry after switching back"),
            }
        }
    }

    fn has_label(widget: &gtk::Widget, target: &str) -> bool {
        if widget
            .downcast_ref::<gtk::Label>()
            .is_some_and(|l| l.text() == target)
        {
            return true;
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if has_label(&c, target) {
                return true;
            }
            child = c.next_sibling();
        }
        false
    }

    fn find_widget<T: IsA<gtk::Widget>>(widget: &gtk::Widget) -> Option<T> {
        if let Ok(found) = widget.clone().downcast::<T>() {
            return Some(found);
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(found) = find_widget::<T>(&c) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn local_sqlite_serves_season_zero_http_and_instant_search_in_both_layouts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        if std::env::var_os("PLENKA_SQLITE_GTK_CHILD").is_none() {
            let root =
                std::env::temp_dir().join(format!("plenka-sqlite-gtk-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir(&root).unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ui::app::ui_mode_tests::local_sqlite_serves_season_zero_http_and_instant_search_in_both_layouts",
                    "--ignored",
                    "--nocapture",
                ])
                .env("PLENKA_SQLITE_GTK_CHILD", "1")
                .env("XDG_CONFIG_HOME", &root)
                .env("XDG_CACHE_HOME", &root)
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
        let meta_hits = std::sync::Arc::new(AtomicUsize::new(0));
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
        let hits = meta_hits.clone();
        let base = runtime().block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let (hits, mut gate) = (hits.clone(), gate_rx.clone());
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            let Ok(b) = sock.read_u8().await else { return };
                            buf.push(b);
                        }
                        let target = String::from_utf8_lossy(&buf)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_string();
                        if target.contains("/Images/") {
                            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            return;
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        if target.starts_with("/Search/Hints") {
                            let _ = gate.wait_for(|open| *open).await;
                        }
                        let _ = sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    });
                }
            });
            format!("http://{addr}")
        });

        let (api, _) = Api::new(crate::api::Client::new(&base, "dev".into()));
        let mut s = api.snapshot();
        s.user_id = Some("alice".into());
        s.token = Some("tok".into());
        api.set_session(s);
        let scope = crate::ui::cache::CacheScope::from_session(&api.snapshot()).unwrap();
        let store = crate::ui::cache::default_store().unwrap();
        let series = crate::api::models::BaseItemDto {
            id: Some("ser-1".into()),
            name: Some("Andor".into()),
            type_field: Some("Series".into()),
            ..Default::default()
        };
        let season = crate::api::models::BaseItemDto {
            id: Some("sn-1".into()),
            name: Some("Season 1".into()),
            type_field: Some("Season".into()),
            series_id: Some("ser-1".into()),
            ..Default::default()
        };
        let ep1 = crate::api::models::BaseItemDto {
            id: Some("ep-1".into()),
            name: Some("Kassa".into()),
            type_field: Some("Episode".into()),
            series_id: Some("ser-1".into()),
            season_id: Some("sn-1".into()),
            index_number: Some(1),
            ..Default::default()
        };
        store
            .save_series_bundle(&scope, "ser-1", &series, &[season], &[ep1], None)
            .unwrap();

        for editorial in [false, true] {
            let sv = SeasonView::new(api.clone(), editorial);
            sv.load("sn-1", "Season 1");
            settle();
            let root: gtk::Widget = sv.widget.clone().upcast();
            assert!(has_label(&root, "Kassa"), "editorial={editorial}");
            assert_eq!(meta_hits.load(Ordering::SeqCst), 0);
        }

        let search = SearchView::new(api, false);
        let sroot: gtk::Widget = search.widget.clone().upcast();
        let entry: gtk::SearchEntry = find_widget(&sroot).unwrap();
        entry.set_text("Ando");
        let deadline = Instant::now() + Duration::from_millis(120);
        while Instant::now() < deadline && !has_label(&sroot, "Andor") {
            while glib::MainContext::default().pending() {
                glib::MainContext::default().iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            has_label(&sroot, "Andor"),
            "local FTS5 must render before remote hints"
        );
        let _ = gate_tx.send(true);
        settle();
        assert!(
            has_label(&sroot, "Andor"),
            "remote 500 must not wipe local hits"
        );
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn card_play_routes_directly_without_pushing_views() {
        use crate::api::session_contract_tests::{read_request, respond};
        use std::sync::{Arc, Mutex};

        if std::env::var_os("PLENKA_DIRECT_PLAY_CHILD").is_none() {
            let root =
                std::env::temp_dir().join(format!("plenka-direct-play-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir(&root).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ui::app::ui_mode_tests::card_play_routes_directly_without_pushing_views",
                    "--ignored",
                ])
                .env("PLENKA_DIRECT_PLAY_CHILD", "1")
                .env("XDG_CONFIG_HOME", &root)
                .env("XDG_CACHE_HOME", &root)
                .env("NO_PROXY", "127.0.0.1,localhost")
                .env("no_proxy", "127.0.0.1,localhost")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&root);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        adw::init().unwrap();
        let listener = runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = seen.clone();
        let server = runtime().spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen_srv = seen_srv.clone();
                tokio::spawn(async move {
                    let req = read_request(&mut socket).await;
                    seen_srv.lock().unwrap().push(format!("{} {}", req.method, req.target));
                    if req.target.starts_with("/Shows/NextUp?") {
                        respond(
                            &mut socket,
                            r#"{"Items":[{"Id":"ep-1","Name":"Pilot","Type":"Episode","SeriesId":"s1","SeasonId":"sn1"}]}"#,
                        )
                        .await;
                    } else {
                        respond(&mut socket, "{}").await;
                    }
                });
            }
        });

        let app = adw::Application::builder()
            .application_id("org.example.plenka.direct_play_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        let app_ref = build_views(&app);
        {
            let a = app_ref.borrow();
            let mut session = a.api.snapshot();
            session.base_url = base;
            session.user_id = Some("user-a".into());
            session.token = Some("token-a".into());
            a.api.set_session(session);
        }
        settle();

        let wait_for = |needle: &str| {
            let (deadline, ctx) = (
                Instant::now() + Duration::from_secs(5),
                glib::MainContext::default(),
            );
            while Instant::now() < deadline {
                while ctx.pending() {
                    ctx.iteration(false);
                }
                if seen.lock().unwrap().iter().any(|r| r == needle) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for {needle}");
        };

        for (json, expected, rtts) in [
            (
                r#"{"Id":"m1","Name":"Dune","Type":"Movie"}"#,
                "POST /Items/m1/PlaybackInfo",
                1,
            ),
            (
                r#"{"Id":"s1","Name":"Andor","Type":"Series"}"#,
                "POST /Items/ep-1/PlaybackInfo",
                2,
            ),
        ] {
            seen.lock().unwrap().clear();
            app_ref
                .borrow_mut()
                .play_item(serde_json::from_str(json).unwrap());
            wait_for(expected);
            assert!(app_ref.borrow().nav_entries.is_empty());
            assert_eq!(seen.lock().unwrap().len(), rtts);
        }
        server.abort();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn repeated_activate_presents_existing_window_without_spawning_duplicates() {
        if std::env::var_os("PLENKA_SINGLE_INSTANCE_CHILD").is_none() {
            let root = std::env::temp_dir().join(format!("plenka-ui-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir(&root).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ui::app::ui_mode_tests::repeated_activate_presents_existing_window_without_spawning_duplicates",
                    "--ignored",
                    "--nocapture",
                ])
                .env("PLENKA_SINGLE_INSTANCE_CHILD", "1")
                .env("XDG_CONFIG_HOME", &root)
                .env("XDG_CACHE_HOME", &root)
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

        adw::init().unwrap();
        let app = adw::Application::builder()
            .application_id("org.example.plenka.single_instance_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.connect_activate(register_views);
        app.register(None::<&gio::Cancellable>).unwrap();

        app.activate();
        settle();
        assert_eq!(app.windows().len(), 1);
        let first_window = app.active_window().unwrap();

        app.activate();
        app.activate();
        settle();
        assert_eq!(app.windows().len(), 1);
        assert_eq!(app.active_window().unwrap(), first_window);
        first_window.close();
    }
}
