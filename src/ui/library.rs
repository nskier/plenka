use std::cell::RefCell;
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::config::{cache_dir, cache_key, enforce_cache_limit, StoredConfig};
use crate::ui::card;
use crate::ui::runtime;
use crate::ui::{Navigate, Play};

pub struct LibraryView {
    pub widget: gtk::Box,
    api: Api,
    flow: gtk::FlowBox,
    spinner: gtk::Spinner,
    title: gtk::Label,
    count: gtk::Label,
    navigate: Rc<RefCell<Option<Navigate>>>,
    play: Rc<RefCell<Option<Play>>>,
    in_flight: Rc<std::cell::Cell<bool>>,
    loaded: Rc<std::cell::Cell<bool>>,
    all_items: Rc<RefCell<Vec<BaseItemDto>>>,
    shown_items: Rc<std::cell::Cell<usize>>,
}

impl LibraryView {
    pub fn new(api: Api) -> Self {
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.add_css_class("title-1");
        title.add_css_class("heading");
        let count = gtk::Label::new(None);
        count.set_xalign(1.0);
        count.set_valign(gtk::Align::Center);
        count.add_css_class("dim-label");
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        heading.append(&title);
        heading.append(&count);

        let spinner = gtk::Spinner::new();
        spinner.set_halign(gtk::Align::Start);

        let flow = gtk::FlowBox::new();
        // GTK treats zero as its default rather than as an unlimited value.
        flow.set_max_children_per_line(1000);
        flow.set_min_children_per_line(1);
        flow.set_homogeneous(false);
        flow.set_row_spacing(16);
        flow.set_column_spacing(16);
        flow.set_selection_mode(gtk::SelectionMode::None);
        flow.set_hexpand(true);
        flow.set_halign(gtk::Align::Center);
        flow.set_valign(gtk::Align::Start);

        let flow_scroller = gtk::ScrolledWindow::new();
        flow_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        flow_scroller.set_child(Some(&flow));
        flow_scroller.set_vexpand(true);
        let navigate = Rc::new(RefCell::new(None::<Navigate>));
        let play = Rc::new(RefCell::new(None::<Play>));
        let all_items = Rc::new(RefCell::new(Vec::new()));
        let shown_items = Rc::new(std::cell::Cell::new(0));
        {
            let flow = flow.clone();
            let all_items = all_items.clone();
            let shown_items = shown_items.clone();
            let navigate = navigate.clone();
            let play = play.clone();
            let api = api.clone();
            flow_scroller
                .vadjustment()
                .connect_value_changed(move |adjustment| {
                    if adjustment.value() + adjustment.page_size() + 240.0 >= adjustment.upper() {
                        append_next_batch(
                            &flow,
                            &api,
                            &all_items,
                            &shown_items,
                            navigate.borrow().clone(),
                            play.borrow().clone(),
                        );
                    }
                });
        }

        let page = gtk::Box::new(gtk::Orientation::Vertical, 12);
        page.set_margin_top(16);
        page.set_margin_bottom(16);
        page.set_margin_start(16);
        page.set_margin_end(16);
        page.set_vexpand(true);
        page.append(&heading);
        page.append(&spinner);
        page.append(&flow_scroller);

        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(1500);
        clamp.set_tightening_threshold(1100);
        clamp.set_child(Some(&page));
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.append(&clamp);

        LibraryView {
            widget,
            api,
            flow,
            spinner,
            title,
            count,
            navigate,
            play,
            in_flight: Rc::new(std::cell::Cell::new(false)),
            loaded: Rc::new(std::cell::Cell::new(false)),
            all_items,
            shown_items,
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.play.borrow_mut() = Some(cb);
    }

    fn navigator(&self) -> Option<Navigate> {
        self.navigate.borrow().clone()
    }

    pub fn load(&self, parent_id: &str, title: &str) {
        if self.loaded.get() || self.in_flight.get() {
            return;
        }
        self.title.set_text(title);
        let cached = load_library_cache(&self.api, parent_id);
        if let Some(items) = cached {
            for child in crate::ui::children(&self.flow) {
                self.flow.remove(&child);
            }
            *self.all_items.borrow_mut() = items;
            self.count
                .set_text(&format!("{} items", self.all_items.borrow().len()));
            self.shown_items.set(0);
            append_next_batch(
                &self.flow,
                &self.api,
                &self.all_items,
                &self.shown_items,
                self.navigator(),
                self.play.borrow().clone(),
            );
            self.loaded.set(true);
            self.load_items(parent_id, title, true);
        } else {
            self.load_items(parent_id, title, false);
        }
    }

    /// Refresh an already cached library after Jellyfin reports content changes.
    pub fn refresh(&self, parent_id: &str, title: &str) {
        if self.in_flight.get() {
            return;
        }
        self.loaded.set(false);
        self.load_items(parent_id, title, false);
    }

    /// Mark cached data stale without removing the cards currently on screen.
    pub fn invalidate(&self) {
        self.loaded.set(false);
    }

    fn load_items(&self, parent_id: &str, title: &str, keep_existing: bool) {
        self.in_flight.set(true);
        self.title.set_text(title);

        if !keep_existing {
            for child in crate::ui::children(&self.flow) {
                self.flow.remove(&child);
            }
        }

        self.spinner.start();
        let api_fetch = self.api.clone();
        let api_card = self.api.clone();
        let parent_id = parent_id.to_string();
        let navigate = self.navigator();
        let play = self.play.borrow().clone();
        let flow = self.flow.clone();
        let spinner = self.spinner.clone();
        let count = self.count.clone();
        let in_flight_flag = self.in_flight.clone();
        let loaded_flag = self.loaded.clone();
        let all_items = self.all_items.clone();
        let shown_items = self.shown_items.clone();
        let cache_path = library_cache_path(&self.api, &parent_id);

        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api_fetch
                .items_with_total(
                    Some(&parent_id),
                    crate::api::models::LIBRARY_BROWSE_ITEM_TYPES,
                    true,
                    Some("SortName"),
                    Some("Ascending"),
                    None,
                    None,
                    Some(200),
                )
                .await;
            let _ = tx.send(result).await;
        });

        glib::spawn_future_local(async move {
            loop {
                match rx.recv().await {
                    Ok(Ok((items, total))) => {
                        spinner.stop();
                        count.set_text(&format!("{total} items"));
                        if let Some(parent) = cache_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                            let _ = std::fs::write(
                                &cache_path,
                                serde_json::to_vec(&items).unwrap_or_default(),
                            );
                            enforce_cache_limit(StoredConfig::load().cache_size_mb);
                        }
                        for child in crate::ui::children(&flow) {
                            flow.remove(&child);
                        }
                        *all_items.borrow_mut() = items;
                        shown_items.set(0);
                        append_next_batch(
                            &flow,
                            &api_card,
                            &all_items,
                            &shown_items,
                            navigate.clone(),
                            play.clone(),
                        );
                        loaded_flag.set(true);
                        in_flight_flag.set(false);
                        break;
                    }
                    Ok(Err(_)) => {
                        spinner.stop();
                        in_flight_flag.set(false);
                        break;
                    }
                    _ => {
                        spinner.stop();
                        in_flight_flag.set(false);
                        break;
                    }
                }
            }
        });
    }
}

pub(crate) fn append_next_batch(
    flow: &gtk::FlowBox,
    api: &Api,
    all_items: &Rc<RefCell<Vec<BaseItemDto>>>,
    shown_items: &Rc<std::cell::Cell<usize>>,
    navigate: Option<Navigate>,
    play: Option<Play>,
) {
    let start = shown_items.get();
    let items = all_items.borrow();
    if start >= items.len() {
        return;
    }
    let columns = if flow.width() > 0 {
        ((flow.width() + 16) / (180 + 16)).max(1) as usize
    } else {
        4
    };
    let end = (start + columns * 8).min(items.len());
    let batch = items[start..end].to_vec();
    drop(items);
    append_items(flow, api, batch, navigate, play);
    shown_items.set(end);
}

fn append_items(
    flow: &gtk::FlowBox,
    api: &Api,
    items: Vec<BaseItemDto>,
    navigate: Option<Navigate>,
    play: Option<Play>,
) {
    for item in items {
        if item.id.is_none()
            || !matches!(
                item.item_type(),
                "Movie" | "Series" | "Video" | "MusicVideo" | "BoxSet"
            )
        {
            continue;
        }
        let card = card::build(
            api,
            &item,
            card::CARD_WIDTH,
            false,
            navigate.clone(),
            play.clone(),
        );
        flow.append(&card);
    }
}

fn library_cache_path(api: &Api, library_id: &str) -> std::path::PathBuf {
    let session = api.snapshot();
    cache_dir().join("libraries").join(format!(
        "{}.json",
        cache_key(&[
            &session.base_url,
            session.user_id.as_deref().unwrap_or_default(),
            library_id,
        ])
    ))
}

fn load_library_cache(api: &Api, library_id: &str) -> Option<Vec<BaseItemDto>> {
    let bytes = std::fs::read(library_cache_path(api, library_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}
