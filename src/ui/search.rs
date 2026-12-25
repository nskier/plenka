use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::cache::{self, CacheScope};
use crate::ui::library::LazyCardGrid;
use crate::ui::task::TaskSlot;
use crate::ui::{Navigate, Play};

const REMOTE_SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Default)]
struct SearchState {
    local: Vec<BaseItemDto>,
    local_total: usize,
    remote: Option<(Vec<BaseItemDto>, usize)>,
}

impl SearchState {
    fn render(
        &self,
        count: &adw::glib::WeakRef<gtk::Label>,
        grid: &crate::ui::library::WeakLazyCardGrid,
        remote_done: bool,
    ) {
        let (remote_items, remote_total) = self.remote.clone().unwrap_or_default();
        let merged = merge_search_results(&self.local, remote_items);
        let total = merged.len().max(self.local_total).max(remote_total);
        if let Some(c) = count.upgrade() {
            c.set_text(&if total > 0 || remote_done || self.remote.is_some() {
                format!("{total} items")
            } else {
                String::new()
            });
        }
        if let Some(g) = grid.upgrade() {
            if merged.is_empty() {
                g.clear();
            } else {
                g.set_items_if_changed(merged);
            }
        }
    }
}

pub(crate) fn merge_search_results(
    local: &[BaseItemDto],
    remote: Vec<BaseItemDto>,
) -> Vec<BaseItemDto> {
    let mut seen = HashSet::with_capacity(local.len() + remote.len());
    local
        .iter()
        .cloned()
        .chain(remote)
        .filter(|i| {
            i.id.as_deref()
                .is_some_and(|id| !id.is_empty() && seen.insert(id.to_string()))
        })
        .collect()
}

pub struct SearchView {
    pub widget: gtk::Box,
    entry: gtk::SearchEntry,
    grid: LazyCardGrid,
    content: gtk::Stack,
    title: gtk::Label,
    count: gtk::Label,
    spinner: gtk::Spinner,
    local_slot: Rc<TaskSlot>,
    remote_slot: Rc<TaskSlot>,
    state: Rc<RefCell<SearchState>>,
}

impl SearchView {
    pub fn new(api: Api, editorial: bool) -> Self {
        let entry = gtk::SearchEntry::new();
        entry.set_placeholder_text(Some("Search Jellyfin"));
        entry.set_search_delay(0);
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

        let local_slot = Rc::new(TaskSlot::new());
        let remote_slot = Rc::new(TaskSlot::new());
        let state = Rc::new(RefCell::new(SearchState::default()));

        {
            let content_weak = content.downgrade();
            let title_weak = title.downgrade();
            let spinner_weak = spinner.downgrade();
            let count_weak = count.downgrade();
            let grid_weak = grid.downgrade();
            let local_slot = local_slot.clone();
            let remote_slot = remote_slot.clone();
            let state = state.clone();
            entry.connect_search_changed(move |entry| {
                let (Some(content), Some(title), Some(spinner), Some(count), Some(grid)) = (
                    content_weak.upgrade(),
                    title_weak.upgrade(),
                    spinner_weak.upgrade(),
                    count_weak.upgrade(),
                    grid_weak.upgrade(),
                ) else {
                    return;
                };

                local_slot.cancel();
                remote_slot.cancel();
                *state.borrow_mut() = SearchState::default();
                spinner.stop();

                let query = entry.text().trim().to_string();
                if query.is_empty() {
                    grid.clear();
                    count.set_text("");
                    content.set_visible_child_name("empty");
                    return;
                }

                title.set_text(&format!("Results for \"{query}\""));
                content.set_visible_child_name("results");
                spinner.start();

                let local_q = query.clone();
                let (count_l, grid_l, state_l) =
                    (count.downgrade(), grid.downgrade(), state.clone());
                local_slot.spawn_with(
                    &api,
                    move |_, session, _| async move {
                        let scope = CacheScope::from_session(&session)?;
                        cache::with_store(move |s| s.search_local_items(&scope, &local_q, 200))
                            .await
                    },
                    move |_, res| {
                        let (items, total) = res.unwrap_or_default();
                        let mut st = state_l.borrow_mut();
                        st.local = items;
                        st.local_total = total;
                        st.render(&count_l, &grid_l, false);
                    },
                );

                let (spinner_r, count_r, grid_r, state_r) = (
                    spinner.downgrade(),
                    count.downgrade(),
                    grid.downgrade(),
                    state.clone(),
                );
                remote_slot.spawn_with(
                    &api,
                    move |api, session, gen| async move {
                        tokio::time::sleep(REMOTE_SEARCH_DEBOUNCE).await;
                        let res = api.search_hints(&session, gen, &query, 200).await;
                        if let Ok((ref items, _)) = res {
                            if api.generation() == gen && !items.is_empty() {
                                if let Some(sc) = CacheScope::from_session(&session) {
                                    let items = items.clone();
                                    let _ = cache::with_store(move |s| {
                                        s.upsert_items(&sc, &items, false)
                                    })
                                    .await;
                                }
                            }
                        }
                        res
                    },
                    move |_, result| {
                        if let Some(sp) = spinner_r.upgrade() {
                            sp.stop();
                        }
                        let mut st = state_r.borrow_mut();
                        if let Ok((remote_items, remote_total)) = result {
                            st.remote = Some((remote_items, remote_total));
                        }
                        st.render(&count_r, &grid_r, true);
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
            local_slot,
            remote_slot,
            state,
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
        self.local_slot.cancel();
        self.remote_slot.cancel();
        *self.state.borrow_mut() = SearchState::default();
        self.entry.set_text("");
        self.grid.clear();
        self.spinner.stop();
        self.title.set_text("");
        self.count.set_text("");
        self.content.set_visible_child_name("empty");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_search_results_preserves_local_metadata_and_deduplicates() {
        let local = vec![BaseItemDto {
            id: Some("m1".into()),
            overview: Some("Rich local".into()),
            ..Default::default()
        }];
        let remote = vec![
            BaseItemDto {
                id: Some("m1".into()),
                ..Default::default()
            },
            BaseItemDto {
                id: Some("m2".into()),
                ..Default::default()
            },
            BaseItemDto {
                id: Some("m2".into()),
                ..Default::default()
            },
        ];
        let merged = merge_search_results(&local, remote);
        let ids: Vec<_> = merged.iter().filter_map(|i| i.id.as_deref()).collect();
        assert_eq!(ids, vec!["m1", "m2"]);
        assert_eq!(merged[0].overview.as_deref(), Some("Rich local"));
    }
}
