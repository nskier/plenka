use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::gio;
use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use adw::prelude::*;
use async_channel::bounded;

use crate::api::{Api, ApiEvent, Client, Session};
use crate::config::{enforce_cache_limit, SavedAccount, SavedServer, StoredConfig};
use crate::ui::detail::DetailView;
use crate::ui::home;
use crate::ui::home::HomeView;
use crate::ui::library::LibraryView;
use crate::ui::login::{LoginAction, LoginPage};
use crate::ui::preferences;
use crate::ui::search::SearchView;
use crate::ui::season::SeasonView;
use crate::ui::series::SeriesView;
use crate::ui::{runtime, Navigate, Play};

type AppRef = Rc<RefCell<App>>;

#[cfg(test)]
#[path = "connection_contract_tests.rs"]
mod connection_contract_tests;

struct App {
    api: Api,
    config: StoredConfig,
    toast: adw::ToastOverlay,
    stack: gtk::Stack,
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
    search_view: SearchView,
    search_page: adw::NavigationPage,
    detail_view: Option<DetailView>,
    detail_page: Option<adw::NavigationPage>,
    detail_target: Option<(String, String)>,
    series_view: Option<SeriesView>,
    series_page: Option<adw::NavigationPage>,
    series_target: Option<(String, String)>,
    season_view: Option<SeasonView>,
    season_page: Option<adw::NavigationPage>,
    season_target: Option<(String, String)>,
    local_content_change_until: Option<Instant>,
}

pub fn register_views(app: &adw::Application) {
    build_views(app);
}

fn build_views(app: &adw::Application) -> AppRef {
    let config = StoredConfig::load();
    enforce_cache_limit(config.cache_size_mb);
    apply_theme(&config.theme);
    let device_id = config.device_id();
    let base_url = config.server_url.clone().unwrap_or_default();

    let client = Client::new(&base_url, device_id);
    let (api, events) = Api::new(client);
    {
        let mut seeded = api.snapshot();
        seeded.user_id = config.user_id.clone();
        seeded.server_id = config.server_id.clone();
        seeded.server_name = config.server_name.clone();
        api.set_session(seeded);
    }
    let boot_generation = api.generation();

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .default_width(1280)
        .default_height(800)
        .title("Jellyfin")
        .build();

    let toast = adw::ToastOverlay::new();
    window.set_content(Some(&toast));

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
    let home_view = HomeView::new(api.clone());
    let search_view = SearchView::new(api.clone());
    let search_page = adw::NavigationPage::builder()
        .title("Search")
        .child(&search_view.widget)
        .build();
    home_view.set_section_preferences(
        config.home_section_order.clone(),
        config.hidden_home_sections.clone(),
    );
    home_view.set_use_episode_images(config.use_episode_images);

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
    switcher.connect_policy_notify({
        let switcher_bar = switcher_bar.clone();
        move |switcher| {
            switcher_bar.set_reveal(switcher.policy() == adw::ViewSwitcherPolicy::Narrow);
        }
    });
    let tab_click = gtk::GestureClick::new();
    tab_click.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let navigation = nav.clone();
        let root_page = root_page.clone();
        tab_click.connect_pressed(move |_, _, _, _| {
            navigation.pop_to_page(&root_page);
        });
    }
    switcher.add_controller(tab_click);
    let tab_bar_click = gtk::GestureClick::new();
    tab_bar_click.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let navigation = nav.clone();
        let root_page = root_page.clone();
        tab_bar_click.connect_pressed(move |_, _, _, _| {
            navigation.pop_to_page(&root_page);
        });
    }
    switcher_bar.add_controller(tab_bar_click);

    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&switcher));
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

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&nav));
    toolbar.add_bottom_bar(&switcher_bar);

    let responsive_main = adw::BreakpointBin::new();
    responsive_main.set_size_request(280, 1);
    responsive_main.set_child(Some(&toolbar));
    let narrow_main =
        adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 700px").unwrap());
    narrow_main.add_setter(
        &switcher,
        "policy",
        Some(&adw::ViewSwitcherPolicy::Narrow.to_value()),
    );
    narrow_main.add_setter(&switcher, "visible", Some(&false.to_value()));
    responsive_main.add_breakpoint(narrow_main);

    let main_widget: gtk::Widget = responsive_main.upcast();

    let stack = gtk::Stack::new();
    stack.add_named(&login_page.widget, Some("login"));
    stack.add_named(&main_widget, Some("main"));
    stack.set_visible_child_name("login");
    toast.set_child(Some(&stack));

    let app: AppRef = Rc::new(RefCell::new(App {
        api: api.clone(),
        config: config.clone(),
        toast: toast.clone(),
        stack: stack.clone(),
        nav: nav.clone(),
        root_page: root_page.clone(),
        root_stack: root_stack.clone(),
        home_view,
        libraries: Vec::new(),
        library_views: HashMap::new(),
        nav_targets: HashMap::new(),
        login_page,
        selected_server: selected.map(|server| server.url),
        navigate: Rc::new(|_, _, _| {}),
        play: Rc::new(|_, _, _| {}),
        search_view,
        search_page,
        detail_view: None,
        detail_page: None,
        detail_target: None,
        series_view: None,
        series_page: None,
        series_target: None,
        season_view: None,
        season_page: None,
        season_target: None,
        local_content_change_until: None,
    }));
    app.borrow_mut()
        .nav_targets
        .insert("home".to_string(), "Home".to_string());

    let actions = gio::SimpleActionGroup::new();
    let sign_out = gio::SimpleAction::new("sign-out", None);
    {
        let rc = app.clone();
        sign_out.connect_activate(move |_, _| {
            rc.borrow_mut().logout();
        });
    }
    actions.add_action(&sign_out);

    let preferences = gio::SimpleAction::new("preferences", None);
    {
        let rc = app.clone();
        let parent = window.clone();
        preferences.connect_activate(move |_, _| {
            show_preferences(&rc, &parent);
        });
    }
    actions.add_action(&preferences);
    menu_button.insert_action_group("win", Some(&actions));

    wire_app(&app);

    // Wire the header controls (created above).
    {
        let rc = app.clone();
        back_button.connect_clicked(move |_| {
            let nav = rc.borrow().nav.clone();
            if !nav.pop() {
                rc.borrow_mut().open_accounts();
            }
        });
    }
    {
        let rc = app.clone();
        search_button.connect_clicked(move |_| {
            rc.borrow_mut().open_search();
        });
    }
    {
        let navigation = nav.clone();
        let root_stack = root_stack.clone();
        let back_button = back_button.clone();
        let root_stack_signal = root_stack.clone();
        let update: Rc<dyn Fn()> =
            Rc::new(move || update_back_tooltip(&navigation, &root_stack, &back_button));
        update();
        let update_pushed = update.clone();
        nav.connect_pushed(move |_| update_pushed());
        let update_popped = update.clone();
        nav.connect_popped(move |_, _| update_popped());
        let update_visible = update.clone();
        nav.connect_visible_page_notify(move |_| update_visible());
        root_stack_signal.connect_notify_local(Some("visible-child-name"), move |_, _| update());
    }
    {
        let rc = app.clone();
        resync_button.connect_clicked(move |_| {
            rc.borrow_mut().refresh_content(true);
        });
    }

    window.present();

    // Process API events (e.g. session expiry) on the main loop.
    let events_app = app.clone();
    glib::spawn_future_local(async move {
        let mut events = events;
        while let Some(ev) = events.recv().await {
            match ev {
                ApiEvent::AuthFailed(generation) => {
                    let mut a = events_app.borrow_mut();
                    if a.api.generation() == generation && a.api.is_authenticated() {
                        a.logout();
                        a.show_login("Session expired. Please log in again.");
                    }
                }
                ApiEvent::ContentChanged => {
                    let mut app = events_app.borrow_mut();
                    if !app.api.is_authenticated() {
                        continue;
                    }
                    let refresh_open_pages = app
                        .local_content_change_until
                        .is_none_or(|until| Instant::now() >= until);
                    app.refresh_content(refresh_open_pages);
                }
                ApiEvent::LocalContentChanged => {
                    let mut app = events_app.borrow_mut();
                    if !app.api.is_authenticated() {
                        continue;
                    }
                    app.local_content_change_until = Some(Instant::now() + Duration::from_secs(2));
                    app.refresh_content(false);
                }
                ApiEvent::WebSocketConnected => {}
                _ => {}
            }
        }
    });

    let websocket_api = api.clone();
    runtime().spawn(async move {
        websocket_api.websocket_sync_loop().await;
    });

    // Try to restore a stored session after the first idle cycle.
    let boot_app = app.clone();
    glib::idle_add_local(move || {
        let rc = boot_app.clone();
        let mut app = boot_app.borrow_mut();
        if app.api.generation() == boot_generation {
            app.attempt_auto_login(&rc);
        }
        glib::ControlFlow::Break
    });
    app
}

fn update_back_tooltip(
    navigation: &adw::NavigationView,
    _root_stack: &adw::ViewStack,
    back_button: &gtk::Button,
) {
    let tooltip = navigation
        .visible_page()
        .and_then(|page| navigation.previous_page(&page))
        .map(|page| format!("Back to {}", page.title()))
        .unwrap_or_else(|| "Back to Accounts".to_string());
    back_button.set_tooltip_text(Some(&tooltip));
}

impl App {
    fn navigate(&self) -> Navigate {
        self.navigate.clone()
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

    fn refresh_after_login(&mut self, self_rc: &AppRef) {
        self.home_view.refresh();
        self.build_topbar_libraries(self_rc);
        let api = self.api.clone();
        runtime().spawn(async move {
            crate::ui::series::refresh_cached_series(&api).await;
            crate::ui::detail::refresh_cached_details(&api).await;
        });
    }

    fn refresh_content(&mut self, refresh_open_pages: bool) {
        self.home_view.refresh();
        for view in self.library_views.values() {
            view.invalidate();
        }
        let Some(id) = self
            .root_stack
            .visible_child_name()
            .map(|name| name.to_string())
        else {
            return;
        };
        let Some(name) = self.nav_targets.get(&id).cloned() else {
            return;
        };
        if let Some(view) = self.library_views.get(&id) {
            view.refresh(&id, &name);
        }
        if refresh_open_pages
            && self
                .nav
                .visible_page()
                .as_ref()
                .zip(self.detail_page.as_ref())
                .is_some_and(|(visible, page)| visible == page)
        {
            if let (Some(view), Some((id, name))) = (&self.detail_view, self.detail_target.as_ref())
            {
                view.load(id, name);
            }
        }
        if refresh_open_pages
            && self
                .nav
                .visible_page()
                .as_ref()
                .zip(self.series_page.as_ref())
                .is_some_and(|(visible, page)| visible == page)
        {
            if let (Some(view), Some((id, name))) = (&self.series_view, self.series_target.as_ref())
            {
                view.refresh(id, name);
            }
        }
        if refresh_open_pages
            && self
                .nav
                .visible_page()
                .as_ref()
                .zip(self.season_page.as_ref())
                .is_some_and(|(visible, page)| visible == page)
        {
            if let (Some(view), Some((id, name))) = (&self.season_view, self.season_target.as_ref())
            {
                view.load(id, name);
            }
        }
    }

    fn reset_topbar_libraries(&mut self) {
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
        self.home_view.clear();
        self.search_view.clear();
        self.detail_view = None;
        self.detail_page = None;
        self.detail_target = None;
        self.series_view = None;
        self.series_page = None;
        self.series_target = None;
        self.season_view = None;
        self.season_page = None;
        self.season_target = None;
        self.nav_to_root();
        self.reset_topbar_libraries();
        self.root_page.set_title("Home");
    }

    fn install_authenticated_session(&mut self, session: Session, username: String) {
        self.reset_authenticated_views();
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

        if let Some(token) = session.token.as_deref() {
            if let Err(e) = self.config.store_token(token, false) {
                self.toast
                    .add_toast(adw::Toast::new(&format!("Token storage failed: {e}")));
            }
        }
        if let Err(e) = self.config.save() {
            self.toast
                .add_toast(adw::Toast::new(&format!("Config save failed: {e}")));
        }
        self.api.set_session(session);
    }

    fn nav_to_root(&mut self) {
        while self.nav.pop() {}
    }

    fn select_home(&mut self) {
        self.root_stack.set_visible_child_name("home");
        self.root_page.set_title("Home");
        self.nav_to_root();
    }

    fn open_search(&mut self) {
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
        let view = LibraryView::new(self.api.clone());
        view.set_open_item(self.navigate());
        view.set_play_item(self.play());
        let widget = view.widget.clone();
        self.root_stack
            .add_titled_with_icon(&widget, Some(id), name, icon);
        self.library_views.insert(id.to_string(), view);
    }

    fn ordered_libraries(&self) -> Vec<crate::api::models::BaseItemDto> {
        let mut remaining = self.libraries.clone();
        let mut ordered = Vec::with_capacity(remaining.len());
        for id in &self.config.library_order {
            if let Some(index) = remaining
                .iter()
                .position(|library| library.id.as_deref() == Some(id))
            {
                ordered.push(remaining.remove(index));
            }
        }
        ordered.extend(remaining);
        ordered
    }

    fn apply_library_preferences(&mut self) {
        self.root_stack.set_visible_child_name("home");
        self.root_page.set_title("Home");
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
    }

    fn set_library_preferences(&mut self, order: Vec<String>, hidden: Vec<String>) {
        self.config.library_order = order;
        self.config.hidden_libraries = hidden;
        if let Err(error) = self.config.save() {
            self.toast.add_toast(adw::Toast::new(&format!(
                "Preferences save failed: {error}"
            )));
        }
        self.apply_library_preferences();
    }

    fn set_home_preferences(&mut self, order: Vec<String>, hidden: Vec<String>) {
        self.config.home_section_order = order.clone();
        self.config.hidden_home_sections = hidden.clone();
        if let Err(error) = self.config.save() {
            self.toast.add_toast(adw::Toast::new(&format!(
                "Preferences save failed: {error}"
            )));
        }
        self.home_view.set_section_preferences(order, hidden);
    }

    fn set_cache_size(&mut self, size_mb: u32) {
        self.config.cache_size_mb = size_mb;
        let _ = self.config.save();
        enforce_cache_limit(size_mb);
    }

    fn set_theme(&mut self, theme: String) {
        self.config.theme = theme.clone();
        let _ = self.config.save();
        apply_theme(&theme);
    }

    fn set_use_episode_images(&mut self, enabled: bool) {
        self.config.use_episode_images = enabled;
        let _ = self.config.save();
        self.home_view.set_use_episode_images(enabled);
        self.home_view.refresh();
    }

    fn set_play_whole_series(&mut self, enabled: bool) {
        self.config.play_whole_series = enabled;
        let _ = self.config.save();
        if let Some(view) = &self.detail_view {
            view.set_play_whole_series(enabled);
        }
    }

    fn select_library(&mut self, id: &str, name: &str) {
        self.ensure_library_page(id, name, "inode-directory-symbolic");
        if let Some(view) = self.library_views.get(id) {
            view.load(id, name);
        }
        self.root_stack.set_visible_child_name(id);
        self.root_page.set_title(name);
        self.nav_to_root();
    }

    fn open_item(&mut self, id: &str, name: &str, item_type: &str) {
        self.open_item_with_play(id, name, item_type, false);
    }

    fn open_item_with_play(&mut self, id: &str, name: &str, item_type: &str, play: bool) {
        if item_type == "Episode" {
            let current_detail = self
                .detail_page
                .as_ref()
                .zip(self.detail_view.as_ref())
                .filter(|(page, _)| {
                    self.nav
                        .visible_page()
                        .as_ref()
                        .is_some_and(|visible| visible == *page)
                });
            if let Some((page, view)) = current_detail {
                page.set_title(name);
                view.set_play_whole_series(self.config.play_whole_series);
                if play {
                    view.load_and_play(id, name);
                } else {
                    view.load(id, name);
                }
                self.detail_target = Some((id.to_string(), name.to_string()));
                return;
            }
        }
        if item_type == "Series" {
            let view = SeriesView::new(self.api.clone());
            view.set_open_item(self.navigate());
            view.set_play_item(self.play());
            let widget = view.widget.clone();
            let page = adw::NavigationPage::builder()
                .title(name)
                .child(&widget)
                .build();
            let id = id.to_string();
            let name = name.to_string();
            self.nav.push(&page);
            if play {
                view.load_and_play(&id, &name);
            } else {
                view.load(&id, &name);
            }
            self.series_view = Some(view);
            self.series_page = Some(page);
            self.series_target = Some((id, name));
        } else if item_type == "Season" {
            let view = SeasonView::new(self.api.clone());
            view.set_open_item(self.navigate());
            let widget = view.widget.clone();
            let page = adw::NavigationPage::builder()
                .title(name)
                .child(&widget)
                .build();
            let id = id.to_string();
            let name = name.to_string();
            self.nav.push(&page);
            view.load(&id, &name);
            self.season_view = Some(view);
            self.season_page = Some(page);
            self.season_target = Some((id, name));
        } else if item_type == "CollectionFolder" {
            self.select_library(id, name);
        } else if matches!(item_type, "Folder" | "BoxSet") {
            let view = LibraryView::new(self.api.clone());
            view.set_open_item(self.navigate());
            let widget = view.widget.clone();
            let page = adw::NavigationPage::builder()
                .title(name)
                .child(&widget)
                .build();
            let id = id.to_string();
            let name = name.to_string();
            self.nav.push(&page);
            view.load(&id, &name);
        } else {
            let view = DetailView::new(self.api.clone());
            view.set_open_item(self.navigate());
            view.set_play_item(self.play());
            view.set_play_whole_series(self.config.play_whole_series);
            let toast = self.toast.clone();
            view.set_error_sink(move |msg| {
                let t = adw::Toast::new(&msg);
                toast.add_toast(t);
            });
            let widget = view.widget.clone();
            let page = adw::NavigationPage::builder()
                .title(name)
                .child(&widget)
                .build();
            let id = id.to_string();
            let name = name.to_string();
            self.nav.push(&page);
            if play {
                view.load_and_play(&id, &name);
            } else {
                view.load(&id, &name);
            }
            self.detail_page = Some(page);
            self.detail_view = Some(view);
            self.detail_target = Some((id, name));
        }
    }

    fn play(&self) -> Play {
        self.play.clone()
    }

    fn logout(&mut self) {
        self.config.clear_token(false);
        self.config.username = None;
        self.config.user_id = None;
        let _ = self.config.save();
        self.open_accounts();
    }

    fn disconnect_session(&mut self) {
        let mut session = self.api.snapshot();
        session.token = None;
        session.user_id = None;
        self.api.set_session(session);
        self.local_content_change_until = None;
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

    fn build_topbar_libraries(&mut self, self_rc: &AppRef) {
        self.reset_topbar_libraries();
        let api = self.api.clone();
        let session = api.snapshot();
        let generation = api.generation();
        let self_rc = self_rc.clone();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api.views_with(&session).await;
            let _ = tx.send(result).await;
        });
        glib::spawn_future_local(async move {
            loop {
                match rx.recv().await {
                    Ok(Ok(views)) => {
                        let mut a = self_rc.borrow_mut();
                        if a.api.generation() == generation {
                            a.libraries = views
                                .into_iter()
                                .filter(|view| {
                                    view.is_video_library()
                                        && view.id.as_deref().is_some_and(|id| !id.is_empty())
                                })
                                .collect();
                            a.apply_library_preferences();
                        }
                        break;
                    }
                    _ => break,
                }
            }
        });
    }

    fn attempt_auto_login(&mut self, self_rc: &AppRef) {
        let Some(server) = self.selected_server() else {
            return;
        };
        let Some(account) = server
            .accounts
            .iter()
            .find(|account| Some(&account.user_id) == self.config.user_id.as_ref())
            .cloned()
        else {
            return;
        };
        self.connect_account(self_rc, account, true);
    }

    fn connect_account(&mut self, self_rc: &AppRef, account: SavedAccount, automatic: bool) {
        let Some(server) = self.selected_server() else {
            return;
        };
        self.disconnect_session();
        let generation = self.api.generation();
        let config = self.config.account_config(&server, &account);
        let mut candidate = Session {
            base_url: server.url.clone(),
            server_name: Some(server.name.clone()),
            server_id: server.id.clone(),
            user_id: Some(account.user_id.clone()),
            token: None,
            device_id: self.config.device_id(),
        };
        self.show_login("Reconnecting…");
        let api = self.api.clone();
        let self_rc = self_rc.clone();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = async {
                let token = tokio::task::spawn_blocking(move || config.load_token(false)).await?;
                let Some(token) = token else {
                    return Ok(None);
                };
                candidate.token = Some(token);
                api.views_with(&candidate).await?;
                Ok::<_, anyhow::Error>(Some(candidate))
            }
            .await;
            let _ = tx.send(result).await;
        });
        glib::spawn_future_local(async move {
            let result = rx.recv().await;
            let mut a = self_rc.borrow_mut();
            if a.api.generation() != generation {
                return;
            }
            match result {
                Ok(Ok(Some(session))) => {
                    a.install_authenticated_session(session, account.username);
                    a.refresh_after_login(&self_rc);
                    a.show_main();
                }
                Ok(Ok(None)) => {
                    a.show_login("Select an account to sign in.");
                    if !automatic {
                        a.login_page.add_account(server, Some(account.username));
                    }
                }
                Ok(Err(error)) => {
                    let invalid_token = error
                        .chain()
                        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
                        .any(|cause| {
                            matches!(
                                cause.status(),
                                Some(
                                    reqwest::StatusCode::UNAUTHORIZED
                                        | reqwest::StatusCode::FORBIDDEN
                                )
                            )
                        });
                    if invalid_token {
                        a.show_login("This account needs to sign in again.");
                        if !automatic {
                            a.login_page.add_account(server, Some(account.username));
                        }
                    } else {
                        a.show_login("Could not reconnect. Check the server connection, then select the account to retry.");
                    }
                }
                Err(_) => {
                    a.show_login("Connection task ended unexpectedly. Select an account to retry.")
                }
            }
        });
    }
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
    let library_entries = ordered_preference_entries(
        libraries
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
            .collect(),
        &config.library_order,
        &config.hidden_libraries,
    );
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
    let home_entries = ordered_preference_entries(
        home_entries,
        &config.home_section_order,
        &config.hidden_home_sections,
    );

    let app_ref = app.clone();
    let libraries_changed: preferences::PreferencesChanged = Rc::new(move |order, hidden| {
        app_ref.borrow_mut().set_library_preferences(order, hidden);
    });
    let app_ref = app.clone();
    let home_changed: preferences::PreferencesChanged = Rc::new(move |order, hidden| {
        app_ref.borrow_mut().set_home_preferences(order, hidden);
    });
    let app_ref = app.clone();
    let cache_changed: Rc<dyn Fn(u32)> = Rc::new(move |size_mb| {
        app_ref.borrow_mut().set_cache_size(size_mb);
    });
    let app_ref = app.clone();
    let theme_changed: Rc<dyn Fn(String)> = Rc::new(move |theme| {
        app_ref.borrow_mut().set_theme(theme);
    });
    let app_ref = app.clone();
    let episode_images_changed: Rc<dyn Fn(bool)> = Rc::new(move |enabled| {
        app_ref.borrow_mut().set_use_episode_images(enabled);
    });
    let app_ref = app.clone();
    let playlist_scope_changed: Rc<dyn Fn(bool)> = Rc::new(move |enabled| {
        app_ref.borrow_mut().set_play_whole_series(enabled);
    });
    let dialog = adw::PreferencesDialog::new();
    dialog.set_title("Preferences");
    dialog.add(&preferences::general_page(
        config.cache_size_mb,
        &config.theme,
        config.use_episode_images,
        config.play_whole_series,
        cache_changed,
        theme_changed,
        episode_images_changed,
        playlist_scope_changed,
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
    dialog.present(Some(parent));
}

fn ordered_preference_entries(
    mut remaining: Vec<preferences::PreferenceEntry>,
    order: &[String],
    hidden: &[String],
) -> Vec<preferences::PreferenceEntry> {
    for entry in &mut remaining {
        entry.visible = !hidden.iter().any(|id| id == &entry.id);
    }
    let mut ordered = Vec::with_capacity(remaining.len());
    for id in order {
        if let Some(index) = remaining.iter().position(|entry| &entry.id == id) {
            ordered.push(remaining.remove(index));
        }
    }
    ordered.extend(remaining);
    ordered
}

/// Wire callbacks that need the fully-constructed `App`.
fn wire_app(app: &AppRef) {
    // Shared navigate closure + topbar switcher routing.
    {
        let mut a = app.borrow_mut();
        let root_navigate: Navigate = {
            let rc = app.clone();
            Rc::new(move |id: String, name: String, t: String| {
                rc.borrow_mut().open_item(&id, &name, &t);
            })
        };
        a.navigate = root_navigate.clone();
        a.home_view.set_open_item(root_navigate);
        let rc = app.clone();
        let play: Play = Rc::new(move |id, name, item_type| {
            rc.borrow_mut()
                .open_item_with_play(&id, &name, &item_type, true);
        });
        a.play = play.clone();
        a.home_view.set_play_item(play);
        a.search_view.set_open_item(a.navigate.clone());
        a.search_view.set_play_item(a.play.clone());

        let rc = app.clone();
        let stack = a.root_stack.clone();
        stack.connect_notify_local(Some("visible-child-name"), move |stack, _| {
            let Some(name) = stack.visible_child_name().map(|name| name.to_string()) else {
                return;
            };
            let target = rc
                .try_borrow()
                .ok()
                .and_then(|app| app.nav_targets.get(&name).cloned());
            if name == "home" {
                if let Ok(mut app) = rc.try_borrow_mut() {
                    app.select_home();
                }
            } else if let Some(title) = target {
                if let Ok(mut app) = rc.try_borrow_mut() {
                    app.select_library(&name, &title);
                }
            }
        });
    }

    // Server/account navigation and authentication return to the controller.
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
                    if let Err(error) = a.config.save() {
                        a.toast
                            .add_toast(adw::Toast::new(&format!("Server save failed: {error}")));
                    }
                    a.selected_server = Some(url);
                    a.open_accounts();
                }
                LoginAction::AccountSelected(account) => a.connect_account(&rc, account, false),
                LoginAction::Connected(session, username) => {
                    a.install_authenticated_session(session, username);
                    a.refresh_after_login(&rc);
                    a.show_main();
                }
            }
        });
    }
}
