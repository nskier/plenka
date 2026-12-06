use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::library::append_next_batch;
use crate::ui::{runtime, Navigate, Play};

pub struct SearchView {
    pub widget: gtk::Box,
    entry: gtk::SearchEntry,
    flow: gtk::FlowBox,
    content: gtk::Stack,
    title: gtk::Label,
    count: gtk::Label,
    spinner: gtk::Spinner,
    generation: Rc<Cell<u64>>,
    task: Rc<RefCell<Option<tokio::task::JoinHandle<()>>>>,
    all_items: Rc<RefCell<Vec<BaseItemDto>>>,
    shown_items: Rc<Cell<usize>>,
    navigate: Rc<RefCell<Option<Navigate>>>,
    play: Rc<RefCell<Option<Play>>>,
}

impl SearchView {
    pub fn new(api: Api) -> Self {
        let entry = gtk::SearchEntry::new();
        entry.set_placeholder_text(Some("Search Jellyfin"));
        entry.set_hexpand(true);

        let entry_clamp = adw::Clamp::new();
        entry_clamp.set_maximum_size(640);
        entry_clamp.set_child(Some(&entry));

        let empty_icon = gtk::Image::from_icon_name("system-search-symbolic");
        empty_icon.set_pixel_size(128);
        empty_icon.add_css_class("dim-label");
        let empty_title = gtk::Label::new(Some("Start typing to search"));
        empty_title.add_css_class("title-1");
        empty_title.add_css_class("heading");
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 24);
        empty.set_halign(gtk::Align::Center);
        empty.set_valign(gtk::Align::Center);
        empty.set_vexpand(true);
        empty.append(&empty_icon);
        empty.append(&empty_title);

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
        flow.set_max_children_per_line(1000);
        flow.set_min_children_per_line(1);
        flow.set_homogeneous(false);
        flow.set_row_spacing(16);
        flow.set_column_spacing(16);
        flow.set_selection_mode(gtk::SelectionMode::None);
        flow.set_hexpand(true);
        flow.set_halign(gtk::Align::Center);
        flow.set_valign(gtk::Align::Start);

        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        scroller.set_child(Some(&flow));
        scroller.set_vexpand(true);

        let results = gtk::Box::new(gtk::Orientation::Vertical, 12);
        results.append(&heading);
        results.append(&spinner);
        results.append(&scroller);

        let content = gtk::Stack::new();
        content.add_named(&empty, Some("empty"));
        content.add_named(&results, Some("results"));
        content.set_visible_child_name("empty");
        content.set_vexpand(true);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
        body.set_margin_top(16);
        body.set_margin_bottom(16);
        body.set_margin_start(16);
        body.set_margin_end(16);
        body.set_vexpand(true);
        body.append(&entry_clamp);
        body.append(&content);

        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(1500);
        clamp.set_tightening_threshold(1100);
        clamp.set_child(Some(&body));
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.append(&clamp);

        let generation = Rc::new(Cell::new(0_u64));
        let task = Rc::new(RefCell::new(None::<tokio::task::JoinHandle<()>>));
        let all_items = Rc::new(RefCell::new(Vec::new()));
        let shown_items = Rc::new(Cell::new(0));
        let navigate = Rc::new(RefCell::new(None::<Navigate>));
        let play = Rc::new(RefCell::new(None::<Play>));

        {
            let flow = flow.clone();
            let api = api.clone();
            let all_items = all_items.clone();
            let shown_items = shown_items.clone();
            let navigate = navigate.clone();
            let play = play.clone();
            scroller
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

        {
            let api_search = api.clone();
            let api_cards = api;
            let flow = flow.clone();
            let content = content.clone();
            let title = title.clone();
            let spinner = spinner.clone();
            let count = count.clone();
            let generation = generation.clone();
            let task = task.clone();
            let all_items = all_items.clone();
            let shown_items = shown_items.clone();
            let navigate = navigate.clone();
            let play = play.clone();
            entry.connect_search_changed(move |entry| {
                let query = entry.text().trim().to_string();
                let request = generation.get().wrapping_add(1);
                generation.set(request);
                if let Some(previous) = task.borrow_mut().take() {
                    previous.abort();
                }
                for child in crate::ui::children(&flow) {
                    flow.remove(&child);
                }
                all_items.borrow_mut().clear();
                shown_items.set(0);
                spinner.stop();
                count.set_text("");
                if query.is_empty() {
                    content.set_visible_child_name("empty");
                    return;
                }

                title.set_text(&format!("Results for \"{query}\""));
                content.set_visible_child_name("results");
                spinner.start();
                let (tx, rx) = bounded(1);
                let api = api_search.clone();
                *task.borrow_mut() = Some(runtime().spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(75)).await;
                    let result = api.search_items(&query, 200).await;
                    let _ = tx.send(result).await;
                }));

                let api = api_cards.clone();
                let flow = flow.clone();
                let spinner = spinner.clone();
                let count = count.clone();
                let generation = generation.clone();
                let all_items = all_items.clone();
                let shown_items = shown_items.clone();
                let navigate = navigate.clone();
                let play = play.clone();
                glib::spawn_future_local(async move {
                    let Ok(Ok((session_generation, items, total))) = rx.recv().await else {
                        if generation.get() == request {
                            spinner.stop();
                        }
                        return;
                    };
                    if generation.get() != request || api.generation() != session_generation {
                        return;
                    }
                    spinner.stop();
                    count.set_text(&format!("{total} items"));
                    *all_items.borrow_mut() = items;
                    append_next_batch(
                        &flow,
                        &api,
                        &all_items,
                        &shown_items,
                        navigate.borrow().clone(),
                        play.borrow().clone(),
                    );
                });
            });
        }

        Self {
            widget,
            entry,
            flow,
            content,
            title,
            count,
            spinner,
            generation,
            task,
            all_items,
            shown_items,
            navigate,
            play,
        }
    }

    pub fn set_open_item(&self, callback: Navigate) {
        *self.navigate.borrow_mut() = Some(callback);
    }

    pub fn set_play_item(&self, callback: Play) {
        *self.play.borrow_mut() = Some(callback);
    }

    pub fn focus(&self) {
        self.entry.grab_focus();
    }

    pub fn clear(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(task) = self.task.borrow_mut().take() {
            task.abort();
        }
        self.entry.set_text("");
        for child in crate::ui::children(&self.flow) {
            self.flow.remove(&child);
        }
        self.all_items.borrow_mut().clear();
        self.shown_items.set(0);
        self.spinner.stop();
        self.title.set_text("");
        self.count.set_text("");
        self.content.set_visible_child_name("empty");
    }
}
