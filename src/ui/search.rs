use std::rc::Rc;
use std::time::Duration;

use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::Api;
use crate::ui::library::LazyCardGrid;
use crate::ui::task::TaskSlot;
use crate::ui::{Navigate, Play};

pub(crate) const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

pub struct SearchView {
    pub widget: gtk::Box,
    entry: gtk::SearchEntry,
    grid: LazyCardGrid,
    content: gtk::Stack,
    title: gtk::Label,
    count: gtk::Label,
    spinner: gtk::Spinner,
    search_slot: Rc<TaskSlot>,
}

impl SearchView {
    pub fn new(api: Api, editorial: bool) -> Self {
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

        let grid = LazyCardGrid::new(api.clone(), editorial);

        let results = gtk::Box::new(gtk::Orientation::Vertical, 12);
        results.append(&heading);
        results.append(&spinner);
        results.append(&grid.scroller);

        let content = gtk::Stack::new();
        content.add_named(&empty, Some("empty"));
        content.add_named(&results, Some("results"));
        content.set_visible_child_name("empty");
        content.set_vexpand(true);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
        if editorial {
            body.set_margin_top(72);
            body.set_margin_bottom(24);
            body.set_margin_start(44);
            body.set_margin_end(44);
            body.set_hexpand(true);
        } else {
            body.set_margin_top(16);
            body.set_margin_bottom(16);
            body.set_margin_start(16);
            body.set_margin_end(16);
        }
        body.set_vexpand(true);
        body.append(&entry_clamp);
        body.append(&content);

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        if editorial {
            widget.append(&body);
        } else {
            let clamp = adw::Clamp::new();
            clamp.set_maximum_size(1500);
            clamp.set_tightening_threshold(1100);
            clamp.set_child(Some(&body));
            widget.append(&clamp);
        }

        let search_slot = Rc::new(TaskSlot::new());

        {
            let content_weak = content.downgrade();
            let title_weak = title.downgrade();
            let spinner_weak = spinner.downgrade();
            let count_weak = count.downgrade();
            let grid_weak = grid.downgrade();
            let slot = search_slot.clone();
            entry.connect_search_changed(move |entry| {
                let Some(content) = content_weak.upgrade() else {
                    return;
                };
                let Some(title) = title_weak.upgrade() else {
                    return;
                };
                let Some(spinner) = spinner_weak.upgrade() else {
                    return;
                };
                let Some(count) = count_weak.upgrade() else {
                    return;
                };
                let Some(grid) = grid_weak.upgrade() else {
                    return;
                };

                let query = entry.text().trim().to_string();
                if query.is_empty() {
                    slot.cancel();
                    grid.clear();
                    spinner.stop();
                    count.set_text("");
                    content.set_visible_child_name("empty");
                    return;
                }

                slot.cancel();
                title.set_text(&format!("Results for \"{query}\""));
                content.set_visible_child_name("results");
                spinner.start();

                let spinner_done = spinner.downgrade();
                let count_done = count.downgrade();
                let grid_done = grid.downgrade();
                slot.spawn_with(
                    &api,
                    move |api, _, _| async move {
                        tokio::time::sleep(SEARCH_DEBOUNCE).await;
                        api.search_items(&query, 200).await
                    },
                    move |guard, result| {
                        if let Some(spinner) = spinner_done.upgrade() {
                            spinner.stop();
                        }
                        let Ok((session_generation, items, total)) = result else {
                            return;
                        };
                        if session_generation != guard.session_generation() {
                            return;
                        }
                        if let Some(count) = count_done.upgrade() {
                            count.set_text(&format!("{total} items"));
                        }
                        if let Some(grid) = grid_done.upgrade() {
                            if !grid.items_match(&items) {
                                grid.set_items(items);
                            }
                        }
                    },
                );
            });
        }

        Self {
            widget,
            entry,
            grid,
            content,
            title,
            count,
            spinner,
            search_slot,
        }
    }

    pub fn set_open_item(&self, callback: Navigate) {
        self.grid.set_open_item(callback);
    }

    pub fn set_play_item(&self, callback: Play) {
        self.grid.set_play_item(callback);
    }

    pub fn focus(&self) {
        self.entry.grab_focus();
    }

    pub fn clear(&self) {
        self.search_slot.cancel();
        self.entry.set_text("");
        self.grid.clear();
        self.spinner.stop();
        self.title.set_text("");
        self.count.set_text("");
        self.content.set_visible_child_name("empty");
    }
}
