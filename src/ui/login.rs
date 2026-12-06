use std::cell::{Cell, RefCell};
use std::rc::Rc;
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

#[derive(Clone)]
pub struct LoginPage {
    pub widget: gtk::Box,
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
    generation: Rc<Cell<u64>>,
    on_action: Rc<RefCell<Option<ActionHandler>>>,
    active_dialog: Rc<RefCell<Option<glib::WeakRef<adw::Dialog>>>>,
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

        let (server_page, _, servers, server_empty, add_server) = selection_page(
            "Select a server",
            "Choose which Jellyfin server you'd like to use.",
            "No saved servers. Add a server to get started.",
        );
        let (account_page, accounts_group, accounts, account_empty, add_account) = selection_page(
            "Sign in",
            "Select which account you'd like to sign in with.",
            "No saved accounts. Add an account to sign in.",
        );
        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::SlideLeftRight);
        stack.add_named(&server_page, Some("servers"));
        stack.add_named(&account_page, Some("accounts"));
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

        let page = Self {
            widget,
            api,
            stack,
            title,
            back,
            servers,
            accounts,
            accounts_group,
            server_empty,
            account_empty,
            status,
            generation: Rc::new(Cell::new(0)),
            on_action: Rc::new(RefCell::new(None)),
            active_dialog: Rc::new(RefCell::new(None)),
        };
        let cloned = page.clone();
        page.back
            .connect_clicked(move |_| cloned.emit(LoginAction::Servers));
        let cloned = page.clone();
        add_server.connect_clicked(move |_| cloned.emit(LoginAction::AddServer));
        let cloned = page.clone();
        add_account.connect_clicked(move |_| cloned.emit(LoginAction::AddAccount));
        page.show_servers(&config);
        page
    }

    pub fn set_on_action(&self, callback: impl Fn(LoginAction) + 'static) {
        *self.on_action.borrow_mut() = Some(Rc::new(callback));
    }

    fn emit(&self, action: LoginAction) {
        let callback = self.on_action.borrow().clone();
        if let Some(callback) = callback {
            callback(action);
        }
    }

    pub fn set_status(&self, message: &str) {
        self.status.set_text(message);
        self.status.set_visible(!message.is_empty());
    }

    pub fn show_servers(&self, config: &StoredConfig) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.cancel_dialog();
        self.title.set_text("Servers");
        self.back.set_visible(false);
        self.stack.set_visible_child_name("servers");
        self.set_status("");
        for child in crate::ui::children(&self.servers) {
            self.servers.remove(&child);
        }
        self.server_empty.set_visible(config.servers.is_empty());
        for server in &config.servers {
            let row = selection_row(&server.name, Some(&server.url));
            let page = self.clone();
            let url = server.url.clone();
            row.connect_activated(move |_| page.emit(LoginAction::ServerSelected(url.clone())));
            self.servers.append(&row);
        }
    }

    pub fn show_accounts(&self, server: SavedServer) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.cancel_dialog();
        self.title.set_text("Accounts");
        self.back.set_visible(true);
        self.stack.set_visible_child_name("accounts");
        self.accounts_group
            .set_title(&format!("Sign in to {}", server.name));
        self.set_status("");
        for child in crate::ui::children(&self.accounts) {
            self.accounts.remove(&child);
        }
        self.account_empty.set_visible(server.accounts.is_empty());
        for account in &server.accounts {
            let row = selection_row(&account.username, None);
            row.add_prefix(&adw::Avatar::new(40, Some(&account.username), true));
            let page = self.clone();
            let account = account.clone();
            row.connect_activated(move |_| {
                page.emit(LoginAction::AccountSelected(account.clone()))
            });
            self.accounts.append(&row);
        }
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

    pub fn add_server(&self) {
        let (dialog, content) = dialog_content("Add a Server");
        self.track_dialog(&dialog);
        let work = DialogWork::new(&dialog, self);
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

        discover.connect_clicked({
            let work = work.clone();
            let results = results.clone();
            let url = url.clone();
            move |button| {
                let button = button.clone();
                let work = work.clone();
                let results = results.clone();
                let url = url.clone();
                let status = discovery_status.clone();
                button.set_sensitive(false);
                status.set_text("Scanning the local network…");
                for child in crate::ui::children(&results) {
                    results.remove(&child);
                }
                let (tx, rx) = bounded(1);
                work.track(
                    runtime()
                        .spawn_blocking(move || {
                            let _ = tx.try_send(discovery::discover(2));
                        })
                        .abort_handle(),
                );
                glib::spawn_future_local(async move {
                    let found = rx.recv().await;
                    if !work.current() {
                        return;
                    }
                    button.set_sensitive(true);
                    match found {
                        Ok(found) => {
                            status.set_text(if found.is_empty() {
                                "No servers found. Enter the URL manually."
                            } else {
                                "Select a server below, then click Add server."
                            });
                            for server in found {
                                let Some(address) = server.address else {
                                    continue;
                                };
                                let row = selection_row(
                                    server.name.as_deref().unwrap_or("Jellyfin Server"),
                                    Some(&address),
                                );
                                let entry = url.clone();
                                row.connect_activated(move |_| entry.set_text(&address));
                                results.append(&row);
                            }
                        }
                        Err(_) => status.set_text("Discovery failed. Enter the URL manually."),
                    }
                });
            }
        });
        add.connect_clicked({
            let page = self.clone();
            let dialog = dialog.clone();
            let work = work.clone();
            let url = url.clone();
            move |button| {
                if !button.is_sensitive() || !work.current() {
                    return;
                }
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
                                crate::api::check_public_info(&address).await.map(|info| {
                                    SavedServer {
                                        name: info
                                            .name
                                            .filter(|name| !name.is_empty())
                                            .unwrap_or_else(|| address.clone()),
                                        id: info.id,
                                        url: address,
                                        accounts: Vec::new(),
                                    }
                                });
                            let _ = tx.send(result).await;
                        })
                        .abort_handle(),
                );
                let page = page.clone();
                let dialog = dialog.clone();
                let work = work.clone();
                let button = button.clone();
                let status = status.clone();
                let spinner = spinner.clone();
                glib::spawn_future_local(async move {
                    let result = rx.recv().await;
                    if !work.current() {
                        return;
                    }
                    spinner.stop();
                    spinner.set_visible(false);
                    button.set_sensitive(true);
                    match result {
                        Ok(Ok(server)) => {
                            dialog.close();
                            page.emit(LoginAction::ServerAdded(server));
                        }
                        Ok(Err(error)) => status.set_text(&format!("{error:#}")),
                        Err(_) => status.set_text("Connection task ended unexpectedly."),
                    }
                });
            }
        });
        let submit = add.clone();
        url.connect_entry_activated(move |_| submit.emit_clicked());
        dialog.present(Some(&self.widget));
        discover.emit_clicked();
    }

    pub fn add_account(&self, server: SavedServer, username: Option<String>) {
        let (dialog, content) = dialog_content("Add an Account");
        self.track_dialog(&dialog);
        let work = DialogWork::new(&dialog, self);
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
        let candidate = Session {
            base_url: server.url,
            server_id: server.id,
            server_name: Some(server.name),
            user_id: None,
            token: None,
            device_id: self.api.snapshot().device_id,
        };
        for (button, is_quick) in [(&sign_in, false), (&quick, true)] {
            button.connect_clicked({
                let page = self.clone();
                let dialog = dialog.clone();
                let work = work.clone();
                let candidate = candidate.clone();
                let user = user.clone();
                let password = password.clone();
                let sign_in = sign_in.clone();
                let quick = quick.clone();
                let status = status.clone();
                let spinner = spinner.clone();
                let code = code.clone();
                move |button| {
                    if !button.is_sensitive() || !work.current() { return; }
                    let username = user.text().trim().to_string();
                    if !is_quick && username.is_empty() {
                        status.set_text("Enter a username.");
                        return;
                    }
                    sign_in.set_sensitive(false);
                    quick.set_sensitive(false);
                    code.set_visible(false);
                    spinner.set_visible(true);
                    spinner.start();
                    status.set_text(if is_quick { "Starting Quick Connect…" } else { "Signing in…" });
                    let password_value = password.text().to_string();
                    password.set_text("");
                    let api = page.api.clone();
                    let candidate = candidate.clone();
                    let (tx, rx) = bounded(2);
                    work.track(runtime().spawn(async move {
                        let result = if is_quick {
                            quick_connect(&api, candidate, &tx).await
                        } else {
                            match api.authenticate_with(&candidate, &username, &password_value).await {
                                Ok(result) => candidate.authenticated(result, Some(&username)),
                                Err(error) => Err(error),
                            }
                        };
                        let _ = tx.send(AuthUpdate::Finished(result)).await;
                    }).abort_handle());
                    let page = page.clone();
                    let work = work.clone();
                    let dialog = dialog.clone();
                    let status = status.clone();
                    let spinner = spinner.clone();
                    let sign_in = sign_in.clone();
                    let quick = quick.clone();
                    let code = code.clone();
                    glib::spawn_future_local(async move {
                        while let Ok(update) = rx.recv().await {
                            if !work.current() { return; }
                            match update {
                                AuthUpdate::Code(value) => {
                                    code.set_text(&value);
                                    code.set_visible(true);
                                    status.set_text("In an already signed-in Jellyfin client, open Settings → Quick Connect and enter this code. Waiting for approval…");
                                }
                                AuthUpdate::Finished(result) => {
                                    spinner.stop();
                                    spinner.set_visible(false);
                                    sign_in.set_sensitive(true);
                                    quick.set_sensitive(true);
                                    match result {
                                        Ok((session, username)) => {
                                            dialog.close();
                                            page.emit(LoginAction::Connected(session, username));
                                        }
                                        Err(error) => {
                                            code.set_visible(false);
                                            status.set_text(&format!("{error:#}"));
                                        }
                                    }
                                    return;
                                }
                            }
                        }
                    });
                }
            });
        }
        let submit = sign_in.clone();
        user.connect_entry_activated(move |_| submit.emit_clicked());
        password.connect_entry_activated(move |_| sign_in.emit_clicked());
        dialog.connect_closed(move |_| password.set_text(""));
        dialog.present(Some(&self.widget));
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
    page: LoginPage,
    generation: u64,
    api_generation: u64,
}

impl DialogWork {
    fn new(dialog: &adw::Dialog, page: &LoginPage) -> Self {
        let work = Self {
            closed: Rc::new(Cell::new(false)),
            tasks: Rc::new(RefCell::new(Vec::new())),
            page: page.clone(),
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
        !self.closed.get()
            && self.page.generation.get() == self.generation
            && self.page.api.generation() == self.api_generation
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

fn selection_page(
    title: &str,
    description: &str,
    empty_message: &str,
) -> (
    gtk::ScrolledWindow,
    adw::PreferencesGroup,
    gtk::ListBox,
    gtk::Label,
    gtk::Button,
) {
    let group = adw::PreferencesGroup::new();
    group.set_title(title);
    group.set_description(Some(description));
    let plus = gtk::Button::from_icon_name("list-add-symbolic");
    plus.set_size_request(40, 40);
    plus.set_valign(gtk::Align::Center);
    plus.set_halign(gtk::Align::End);
    plus.set_tooltip_text(Some(if title == "Select a server" {
        "Add a server"
    } else {
        "Add an account"
    }));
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
    (scroller, group, list, empty, plus)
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
