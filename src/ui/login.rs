use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};
use async_channel::bounded;
use tokio::task::AbortHandle;

use crate::api::{discovery, Api, Session};
use crate::config::{SavedAccount, SavedServer, StoredConfig};
use crate::ui::runtime;

#[derive(Clone)]
pub enum LoginAction {
    Servers,
    AddServer,
    AddAccount,
    ServerSelected(String),
    ServerAdded(SavedServer),
    AccountSelected(SavedAccount),
    Connected(Session, String),
}

type ActionHandler = Rc<dyn Fn(LoginAction)>;

struct LoginPageInner {
    api: Api,
    stack: gtk::Stack,
    title: gtk::Label,
    back: gtk::Button,
    servers: gtk::ListBox,
    accounts: gtk::ListBox,
    accounts_group: adw::PreferencesGroup,
    server_empty: gtk::Label,
    account_empty: gtk::Label,
    status: gtk::Label,
    generation: Cell<u64>,
    on_action: RefCell<Option<ActionHandler>>,
    active_dialog: RefCell<Option<glib::WeakRef<adw::Dialog>>>,
}

impl LoginPageInner {
    fn emit(&self, action: LoginAction) {
        let callback = self.on_action.borrow().clone();
        if let Some(callback) = callback {
            callback(action);
        }
    }

    fn set_status(&self, message: &str) {
        self.status.set_text(message);
        self.status.set_visible(!message.is_empty());
    }

    fn cancel_dialog(&self) {
        let dialog = self
            .active_dialog
            .borrow_mut()
            .take()
            .and_then(|dialog| dialog.upgrade());
        if let Some(dialog) = dialog {
            dialog.force_close();
        }
    }

    fn track_dialog(&self, dialog: &adw::Dialog) {
        self.cancel_dialog();
        *self.active_dialog.borrow_mut() = Some(dialog.downgrade());
    }
}

#[derive(Clone)]
pub struct LoginPage {
    pub widget: gtk::Box,
    inner: Rc<LoginPageInner>,
}

impl LoginPage {
    pub fn new(api: Api, config: StoredConfig) -> Self {
        let title = gtk::Label::new(Some("Servers"));
        title.add_css_class("heading");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));
        let back = gtk::Button::from_icon_name("go-previous-symbolic");
        back.set_tooltip_text(Some("Back to Servers"));
        header.pack_start(&back);

        let servers_page = selection_page(
            "Select a server",
            "Choose which Jellyfin server you'd like to use.",
            "No saved servers. Add a server to get started.",
            "Add a server",
        );
        let accounts_page = selection_page(
            "Sign in",
            "Select which account you'd like to sign in with.",
            "No saved accounts. Add an account to sign in.",
            "Add an account",
        );
        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::SlideLeftRight);
        stack.add_named(&servers_page.scroller, Some("servers"));
        stack.add_named(&accounts_page.scroller, Some("accounts"));
        let status = gtk::Label::new(None);
        status.set_wrap(true);
        status.set_margin_bottom(12);
        status.set_visible(false);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&stack);
        content.append(&status);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&content));
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&toolbar);

        let inner = Rc::new(LoginPageInner {
            api,
            stack,
            title,
            back,
            servers: servers_page.list,
            accounts: accounts_page.list,
            accounts_group: accounts_page.group,
            server_empty: servers_page.empty,
            account_empty: accounts_page.empty,
            status,
            generation: Cell::new(0),
            on_action: RefCell::new(None),
            active_dialog: RefCell::new(None),
        });

        connect_action(&inner.back, &inner, || LoginAction::Servers);
        connect_action(&servers_page.add, &inner, || LoginAction::AddServer);
        connect_action(&accounts_page.add, &inner, || LoginAction::AddAccount);

        let page = Self { widget, inner };
        page.show_servers(&config);
        page
    }

    pub fn set_on_action(&self, callback: impl Fn(LoginAction) + 'static) {
        *self.inner.on_action.borrow_mut() = Some(Rc::new(callback));
    }

    pub fn set_status(&self, message: &str) {
        self.inner.set_status(message);
    }

    pub fn show_servers(&self, config: &StoredConfig) {
        let inner = &self.inner;
        inner.generation.set(inner.generation.get().wrapping_add(1));
        inner.cancel_dialog();
        inner.title.set_text("Servers");
        inner.back.set_visible(false);
        inner.stack.set_visible_child_name("servers");
        inner.set_status("");
        for child in crate::ui::children(&inner.servers) {
            inner.servers.remove(&child);
        }
        inner.server_empty.set_visible(config.servers.is_empty());
        for server in &config.servers {
            let row = selection_row(&server.name, Some(&server.url));
            let weak = Rc::downgrade(inner);
            let url = server.url.clone();
            row.connect_activated(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.emit(LoginAction::ServerSelected(url.clone()));
                }
            });
            inner.servers.append(&row);
        }
    }

    pub fn show_accounts(&self, server: SavedServer) {
        let inner = &self.inner;
        inner.generation.set(inner.generation.get().wrapping_add(1));
        inner.cancel_dialog();
        inner.title.set_text("Accounts");
        inner.back.set_visible(true);
        inner.stack.set_visible_child_name("accounts");
        inner
            .accounts_group
            .set_title(&format!("Sign in to {}", server.name));
        inner.set_status("");
        for child in crate::ui::children(&inner.accounts) {
            inner.accounts.remove(&child);
        }
        inner.account_empty.set_visible(server.accounts.is_empty());
        for account in &server.accounts {
            let row = selection_row(&account.username, None);
            row.add_prefix(&adw::Avatar::new(40, Some(&account.username), true));
            let weak = Rc::downgrade(inner);
            let account = account.clone();
            row.connect_activated(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.emit(LoginAction::AccountSelected(account.clone()));
                }
            });
            inner.accounts.append(&row);
        }
    }

    pub fn add_server(&self) {
        let widgets = build_add_server_widgets();
        self.inner.track_dialog(&widgets.dialog);
        let work = DialogWork::new(&widgets.dialog, &self.inner);
        wire_server_discovery(&widgets, &work);
        wire_server_submit(&Rc::downgrade(&self.inner), &widgets, &work);
        let submit = widgets.add.downgrade();
        widgets.url.connect_entry_activated(move |_| {
            if let Some(add) = submit.upgrade() {
                add.emit_clicked();
            }
        });
        widgets.dialog.present(Some(&self.widget));
        widgets.discover.emit_clicked();
    }

    pub fn add_account(&self, server: SavedServer, username: Option<String>) {
        let widgets = build_add_account_widgets(&server, username);
        self.inner.track_dialog(&widgets.dialog);
        let work = DialogWork::new(&widgets.dialog, &self.inner);
        let candidate = Session {
            base_url: server.url,
            server_id: server.id,
            server_name: Some(server.name),
            user_id: None,
            token: None,
            device_id: self.inner.api.snapshot().device_id,
        };
        let weak_inner = Rc::downgrade(&self.inner);
        wire_account_auth_button(&weak_inner, &widgets, &work, &candidate, AuthMode::Password);
        wire_account_auth_button(
            &weak_inner,
            &widgets,
            &work,
            &candidate,
            AuthMode::QuickConnect,
        );
        let submit = widgets.sign_in.downgrade();
        widgets.user.connect_entry_activated(move |_| {
            if let Some(sign_in) = submit.upgrade() {
                sign_in.emit_clicked();
            }
        });
        let submit = widgets.sign_in.downgrade();
        widgets.password.connect_entry_activated(move |_| {
            if let Some(sign_in) = submit.upgrade() {
                sign_in.emit_clicked();
            }
        });
        let password_weak = widgets.password.downgrade();
        widgets.dialog.connect_closed(move |_| {
            if let Some(password) = password_weak.upgrade() {
                password.set_text("");
            }
        });
        widgets.dialog.present(Some(&self.widget));
    }
}

fn connect_action(
    button: &gtk::Button,
    inner: &Rc<LoginPageInner>,
    build_action: impl Fn() -> LoginAction + 'static,
) {
    let weak = Rc::downgrade(inner);
    button.connect_clicked(move |_| {
        if let Some(inner) = weak.upgrade() {
            inner.emit(build_action());
        }
    });
}

struct AddServerWidgets {
    dialog: adw::Dialog,
    url: adw::EntryRow,
    status: gtk::Label,
    spinner: gtk::Spinner,
    add: gtk::Button,
    discover: gtk::Button,
    results: gtk::ListBox,
    discovery_status: gtk::Label,
}

fn build_add_server_widgets() -> AddServerWidgets {
    let (dialog, content) = dialog_content("Add a Server");
    let group = adw::PreferencesGroup::new();
    let url = adw::EntryRow::new();
    url.set_title("Server URL");
    group.add(&url);
    content.append(&group);
    let status = status_label();
    let spinner = dialog_spinner();
    let add = gtk::Button::with_label("Add server");
    add.add_css_class("suggested-action");
    add.add_css_class("pill");
    content.append(&status);
    content.append(&spinner);
    content.append(&add);

    let local = adw::PreferencesGroup::new();
    local.set_title("Local servers");
    let discover = gtk::Button::with_label("Scan again");
    local.set_header_suffix(Some(&discover));
    let results = gtk::ListBox::new();
    results.set_selection_mode(gtk::SelectionMode::None);
    results.add_css_class("boxed-list");
    local.add(&results);
    let discovery_status = status_label();
    local.add(&discovery_status);
    content.append(&local);

    AddServerWidgets {
        dialog,
        url,
        status,
        spinner,
        add,
        discover,
        results,
        discovery_status,
    }
}

fn wire_server_discovery(widgets: &AddServerWidgets, work: &DialogWork) {
    let work = work.clone();
    let results_weak = widgets.results.downgrade();
    let url_weak = widgets.url.downgrade();
    let status_weak = widgets.discovery_status.downgrade();
    widgets.discover.connect_clicked(move |button| {
        let (Some(results), Some(status)) = (results_weak.upgrade(), status_weak.upgrade()) else {
            return;
        };
        button.set_sensitive(false);
        status.set_text("Scanning the local network…");
        for child in crate::ui::children(&results) {
            results.remove(&child);
        }
        let (tx, rx) = bounded(32);
        let (done_tx, done_rx) = bounded(1);
        work.track(
            runtime()
                .spawn(async move {
                    let res = discovery::discover_stream(Duration::from_secs(2), tx).await;
                    let _ = done_tx.send(res).await;
                })
                .abort_handle(),
        );
        let (button_weak, work, results_weak, url_weak, status_weak) = (
            button.downgrade(),
            work.clone(),
            results_weak.clone(),
            url_weak.clone(),
            status_weak.clone(),
        );
        glib::spawn_future_local(async move {
            let mut found = false;
            while let Ok(server) = rx.recv().await {
                if !work.current() {
                    return;
                }
                let Some(results) = results_weak.upgrade() else {
                    return;
                };
                let Some(address) = server.address.or(server.endpoint_address) else {
                    continue;
                };
                let row = selection_row(
                    server.name.as_deref().unwrap_or("Jellyfin Server"),
                    Some(&address),
                );
                let entry = url_weak.clone();
                row.connect_activated(move |_| {
                    if let Some(entry) = entry.upgrade() {
                        entry.set_text(&address);
                    }
                });
                results.append(&row);
                if !found {
                    found = true;
                    if let Some(status) = status_weak.upgrade() {
                        status.set_text("Select a server below, then click Add server.");
                    }
                }
            }
            let finished = done_rx.recv().await;
            if !work.current() {
                return;
            }
            if let Some(button) = button_weak.upgrade() {
                button.set_sensitive(true);
            }
            if let Some(status) = status_weak.upgrade() {
                if !found {
                    status.set_text(match finished {
                        Ok(Ok(())) => "No servers found. Enter the URL manually.",
                        _ => "Discovery failed. Enter the URL manually.",
                    });
                }
            }
        });
    });
}

fn wire_server_submit(page: &Weak<LoginPageInner>, widgets: &AddServerWidgets, work: &DialogWork) {
    let page = page.clone();
    let dialog_weak = widgets.dialog.downgrade();
    let work = work.clone();
    let url_weak = widgets.url.downgrade();
    let status_weak = widgets.status.downgrade();
    let spinner_weak = widgets.spinner.downgrade();
    widgets.add.connect_clicked(move |button| {
        if !button.is_sensitive() || !work.current() {
            return;
        }
        let (Some(url), Some(status), Some(spinner)) = (
            url_weak.upgrade(),
            status_weak.upgrade(),
            spinner_weak.upgrade(),
        ) else {
            return;
        };
        let address = match normalize_server_url(url.text().as_str()) {
            Ok(url) => url,
            Err(error) => {
                status.set_text(&error.to_string());
                return;
            }
        };
        button.set_sensitive(false);
        spinner.set_visible(true);
        spinner.start();
        status.set_text("Connecting to server…");
        let (tx, rx) = bounded(1);
        work.track(
            runtime()
                .spawn(async move {
                    let result =
                        crate::api::check_public_info(&address)
                            .await
                            .map(|info| SavedServer {
                                name: info
                                    .name
                                    .filter(|name| !name.is_empty())
                                    .unwrap_or_else(|| address.clone()),
                                id: info.id,
                                url: address,
                                accounts: Vec::new(),
                            });
                    let _ = tx.send(result).await;
                })
                .abort_handle(),
        );
        let page = page.clone();
        let dialog_weak = dialog_weak.clone();
        let work = work.clone();
        let button_weak = button.downgrade();
        let status_weak = status_weak.clone();
        let spinner_weak = spinner_weak.clone();
        glib::spawn_future_local(async move {
            let result = rx.recv().await;
            if !work.current() {
                return;
            }
            if let Some(spinner) = spinner_weak.upgrade() {
                spinner.stop();
                spinner.set_visible(false);
            }
            if let Some(button) = button_weak.upgrade() {
                button.set_sensitive(true);
            }
            let Some(status) = status_weak.upgrade() else {
                return;
            };
            match result {
                Ok(Ok(server)) => {
                    if let Some(dialog) = dialog_weak.upgrade() {
                        dialog.close();
                    }
                    if let Some(inner) = page.upgrade() {
                        inner.emit(LoginAction::ServerAdded(server));
                    }
                }
                Ok(Err(error)) => status.set_text(&format!("{error:#}")),
                Err(_) => status.set_text("Connection task ended unexpectedly."),
            }
        });
    });
}

struct AddAccountWidgets {
    dialog: adw::Dialog,
    user: adw::EntryRow,
    password: adw::PasswordEntryRow,
    status: gtk::Label,
    code: gtk::Label,
    spinner: gtk::Spinner,
    sign_in: gtk::Button,
    quick: gtk::Button,
}

#[derive(Clone)]
struct AddAccountWidgetsWeak {
    dialog: glib::WeakRef<adw::Dialog>,
    status: glib::WeakRef<gtk::Label>,
    code: glib::WeakRef<gtk::Label>,
    spinner: glib::WeakRef<gtk::Spinner>,
    sign_in: glib::WeakRef<gtk::Button>,
    quick: glib::WeakRef<gtk::Button>,
}

impl AddAccountWidgets {
    fn downgrade(&self) -> AddAccountWidgetsWeak {
        AddAccountWidgetsWeak {
            dialog: self.dialog.downgrade(),
            status: self.status.downgrade(),
            code: self.code.downgrade(),
            spinner: self.spinner.downgrade(),
            sign_in: self.sign_in.downgrade(),
            quick: self.quick.downgrade(),
        }
    }
}

#[derive(Clone, Copy)]
enum AuthMode {
    Password,
    QuickConnect,
}

fn build_add_account_widgets(server: &SavedServer, username: Option<String>) -> AddAccountWidgets {
    let (dialog, content) = dialog_content("Add an Account");
    let group = adw::PreferencesGroup::new();
    group.set_description(Some(&format!("Sign in to {}", server.name)));
    let user = adw::EntryRow::new();
    user.set_title("Username");
    if let Some(username) = username {
        user.set_text(&username);
    }
    let password = adw::PasswordEntryRow::new();
    password.set_title("Password");
    group.add(&user);
    group.add(&password);
    content.append(&group);
    let status = status_label();
    let code = gtk::Label::new(None);
    code.add_css_class("title-1");
    code.set_selectable(true);
    code.set_visible(false);
    let spinner = dialog_spinner();
    let sign_in = gtk::Button::with_label("Sign in");
    sign_in.add_css_class("suggested-action");
    sign_in.add_css_class("pill");
    let quick = gtk::Button::with_label("Quick Connect");
    quick.add_css_class("pill");
    content.append(&code);
    content.append(&status);
    content.append(&spinner);
    content.append(&sign_in);
    content.append(&quick);
    AddAccountWidgets {
        dialog,
        user,
        password,
        status,
        code,
        spinner,
        sign_in,
        quick,
    }
}

fn wire_account_auth_button(
    page: &Weak<LoginPageInner>,
    widgets: &AddAccountWidgets,
    work: &DialogWork,
    candidate: &Session,
    mode: AuthMode,
) {
    let button = match mode {
        AuthMode::Password => &widgets.sign_in,
        AuthMode::QuickConnect => &widgets.quick,
    };
    let page = page.clone();
    let work = work.clone();
    let candidate = candidate.clone();
    let user_weak = widgets.user.downgrade();
    let password_weak = widgets.password.downgrade();
    let weak_widgets = widgets.downgrade();
    button.connect_clicked(move |button| {
        if !button.is_sensitive() || !work.current() {
            return;
        }
        let (
            Some(inner),
            Some(user),
            Some(password),
            Some(sign_in),
            Some(quick),
            Some(status),
            Some(spinner),
            Some(code),
        ) = (
            page.upgrade(),
            user_weak.upgrade(),
            password_weak.upgrade(),
            weak_widgets.sign_in.upgrade(),
            weak_widgets.quick.upgrade(),
            weak_widgets.status.upgrade(),
            weak_widgets.spinner.upgrade(),
            weak_widgets.code.upgrade(),
        )
        else {
            return;
        };

        let username = user.text().trim().to_string();
        if matches!(mode, AuthMode::Password) && username.is_empty() {
            status.set_text("Enter a username.");
            return;
        }
        sign_in.set_sensitive(false);
        quick.set_sensitive(false);
        code.set_visible(false);
        spinner.set_visible(true);
        spinner.start();
        status.set_text(match mode {
            AuthMode::QuickConnect => "Starting Quick Connect…",
            AuthMode::Password => "Signing in…",
        });
        let password_value = password.text().to_string();
        password.set_text("");

        let api = inner.api.clone();
        let candidate = candidate.clone();
        let (tx, rx) = bounded(2);
        work.track(
            runtime()
                .spawn(async move {
                    let result = match mode {
                        AuthMode::QuickConnect => quick_connect(&api, candidate, &tx).await,
                        AuthMode::Password => {
                            match api
                                .authenticate_with(&candidate, &username, &password_value)
                                .await
                            {
                                Ok(result) => candidate.authenticated(result, Some(&username)),
                                Err(error) => Err(error),
                            }
                        }
                    };
                    let _ = tx.send(AuthUpdate::Finished(result)).await;
                })
                .abort_handle(),
        );

        let page = page.clone();
        let work = work.clone();
        let weak_widgets = weak_widgets.clone();
        glib::spawn_future_local(async move {
            while let Ok(update) = rx.recv().await {
                if !work.current() {
                    return;
                }
                if handle_auth_update(&page, &weak_widgets, update) {
                    return;
                }
            }
        });
    });
}

fn handle_auth_update(
    page: &Weak<LoginPageInner>,
    widgets: &AddAccountWidgetsWeak,
    update: AuthUpdate,
) -> bool {
    let Some(status) = widgets.status.upgrade() else {
        return true;
    };
    let Some(code) = widgets.code.upgrade() else {
        return true;
    };
    match update {
        AuthUpdate::Code(value) => {
            code.set_text(&value);
            code.set_visible(true);
            status.set_text(
                "In an already signed-in Jellyfin client, open Settings → Quick Connect and enter this code. Waiting for approval…",
            );
            false
        }
        AuthUpdate::Finished(result) => {
            if let Some(spinner) = widgets.spinner.upgrade() {
                spinner.stop();
                spinner.set_visible(false);
            }
            if let Some(sign_in) = widgets.sign_in.upgrade() {
                sign_in.set_sensitive(true);
            }
            if let Some(quick) = widgets.quick.upgrade() {
                quick.set_sensitive(true);
            }
            match result {
                Ok((session, username)) => {
                    if let Some(dialog) = widgets.dialog.upgrade() {
                        dialog.close();
                    }
                    if let Some(inner) = page.upgrade() {
                        inner.emit(LoginAction::Connected(session, username));
                    }
                }
                Err(error) => {
                    code.set_visible(false);
                    status.set_text(&format!("{error:#}"));
                }
            }
            true
        }
    }
}

enum AuthUpdate {
    Code(String),
    Finished(anyhow::Result<(Session, String)>),
}

async fn quick_connect(
    api: &Api,
    candidate: Session,
    updates: &async_channel::Sender<AuthUpdate>,
) -> anyhow::Result<(Session, String)> {
    anyhow::ensure!(
        api.quick_connect_enabled(&candidate).await?,
        "Quick Connect is disabled on this server."
    );
    let initiation = api.quick_connect_initiate(&candidate).await?;
    let secret = initiation
        .secret
        .ok_or_else(|| anyhow::anyhow!("missing Quick Connect secret"))?;
    let code = initiation
        .code
        .ok_or_else(|| anyhow::anyhow!("missing Quick Connect code"))?;
    updates
        .send(AuthUpdate::Code(code))
        .await
        .map_err(|_| anyhow::anyhow!("Quick Connect dialog closed"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if api
            .quick_connect_status(&candidate, &secret)
            .await?
            .authenticated
        {
            let result = api.authenticate_quick_connect(&candidate, &secret).await?;
            return candidate.authenticated(result, None);
        }
    }
    anyhow::bail!("Quick Connect timed out. Try again to get a new code.")
}

#[derive(Clone)]
struct DialogWork {
    closed: Rc<Cell<bool>>,
    tasks: Rc<RefCell<Vec<AbortHandle>>>,
    page: Weak<LoginPageInner>,
    generation: u64,
    api_generation: u64,
}

impl DialogWork {
    fn new(dialog: &adw::Dialog, page: &Rc<LoginPageInner>) -> Self {
        let work = Self {
            closed: Rc::new(Cell::new(false)),
            tasks: Rc::new(RefCell::new(Vec::new())),
            page: Rc::downgrade(page),
            generation: page.generation.get(),
            api_generation: page.api.generation(),
        };
        let clone = work.clone();
        dialog.connect_closed(move |_| {
            clone.closed.set(true);
            for task in clone.tasks.borrow_mut().drain(..) {
                task.abort();
            }
        });
        work
    }

    fn current(&self) -> bool {
        if self.closed.get() {
            return false;
        }
        let Some(page) = self.page.upgrade() else {
            return false;
        };
        page.generation.get() == self.generation && page.api.generation() == self.api_generation
    }

    fn track(&self, task: AbortHandle) {
        self.tasks.borrow_mut().push(task);
    }
}

fn selection_row(title: &str, subtitle: Option<&str>) -> adw::ActionRow {
    let row = adw::ActionRow::new();
    row.set_title(title);
    row.set_use_markup(false);
    if let Some(subtitle) = subtitle {
        row.set_subtitle(subtitle);
    }
    row.set_activatable(true);
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    row
}

struct SelectionPageParts {
    scroller: gtk::ScrolledWindow,
    group: adw::PreferencesGroup,
    list: gtk::ListBox,
    empty: gtk::Label,
    add: gtk::Button,
}

fn selection_page(
    title: &str,
    description: &str,
    empty_message: &str,
    add_tooltip: &str,
) -> SelectionPageParts {
    let group = adw::PreferencesGroup::new();
    group.set_title(title);
    group.set_description(Some(description));
    let plus = gtk::Button::from_icon_name("list-add-symbolic");
    plus.set_size_request(40, 40);
    plus.set_valign(gtk::Align::Center);
    plus.set_halign(gtk::Align::End);
    plus.set_tooltip_text(Some(add_tooltip));
    group.set_header_suffix(Some(&plus));
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("boxed-list");
    group.add(&list);
    let empty = status_label();
    empty.set_text(empty_message);
    group.add(&empty);
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(760);
    clamp.set_child(Some(&group));
    clamp.set_margin_top(32);
    clamp.set_margin_bottom(32);
    clamp.set_margin_start(24);
    clamp.set_margin_end(24);
    let scroller = gtk::ScrolledWindow::new();
    scroller.set_vexpand(true);
    scroller.set_child(Some(&clamp));
    SelectionPageParts {
        scroller,
        group,
        list,
        empty,
        add: plus,
    }
}

fn status_label() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_wrap(true);
    label.set_xalign(0.0);
    label.add_css_class("dim-label");
    label.set_visible(false);
    label.connect_label_notify(|label| label.set_visible(!label.label().is_empty()));
    label
}

fn dialog_spinner() -> gtk::Spinner {
    let spinner = gtk::Spinner::new();
    spinner.set_halign(gtk::Align::Center);
    spinner.set_size_request(20, 20);
    spinner.set_visible(false);
    spinner
}

fn dialog_content(title: &str) -> (adw::Dialog, gtk::Box) {
    let dialog = adw::Dialog::new();
    dialog.set_title(title);
    dialog.set_follows_content_size(true);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_valign(gtk::Align::Start);
    content.set_margin_start(24);
    content.set_margin_end(24);
    content.set_margin_top(12);
    content.set_margin_bottom(24);
    let scroller = gtk::ScrolledWindow::new();
    scroller.set_propagate_natural_width(true);
    scroller.set_min_content_width(480);
    scroller.set_max_content_width(480);
    scroller.set_propagate_natural_height(true);
    scroller.set_max_content_height(640);
    scroller.set_child(Some(&content));
    toolbar.set_content(Some(&scroller));
    dialog.set_child(Some(&toolbar));
    (dialog, content)
}

fn normalize_server_url(value: &str) -> anyhow::Result<String> {
    let raw = value.trim();
    anyhow::ensure!(!raw.is_empty(), "Enter a server URL.");
    let raw = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let url =
        reqwest::Url::parse(&raw).map_err(|_| anyhow::anyhow!("Enter a valid server URL."))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "Server URL must use HTTP or HTTPS."
    );
    anyhow::ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Server URL must not contain credentials, query parameters, or a fragment."
    );
    Ok(url.to_string().trim_end_matches('/').to_string())
}
