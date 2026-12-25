use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::cache::{self, CacheScope, SyncMode};
use crate::ui::task::TaskSlot;
use crate::ui::{card, Navigate, Play};

#[derive(Clone)]
pub(crate) struct LazyCardGrid {
    pub flow: gtk::FlowBox,
    pub scroller: gtk::ScrolledWindow,
    api: Api,
    all_items: Rc<RefCell<Vec<BaseItemDto>>>,
    shown_items: Rc<Cell<usize>>,
    navigate: Rc<RefCell<Option<Navigate>>>,
    play: Rc<RefCell<Option<Play>>>,
}

impl LazyCardGrid {
    pub fn new(api: Api, editorial: bool) -> Self {
        let flow = gtk::FlowBox::new();
        // GTK treats zero as its default rather than as an unlimited value.
        flow.set_max_children_per_line(1000);
        flow.set_min_children_per_line(1);
        flow.set_homogeneous(false);
        flow.set_row_spacing(16);
        flow.set_column_spacing(16);
        flow.set_selection_mode(gtk::SelectionMode::None);
        flow.set_hexpand(true);
        flow.set_halign(if editorial {
            gtk::Align::Fill
        } else {
            gtk::Align::Center
        });
        flow.set_valign(gtk::Align::Start);

        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        scroller.set_child(Some(&flow));
        scroller.set_vexpand(true);

        let all_items = Rc::new(RefCell::new(Vec::new()));
        let shown_items = Rc::new(Cell::new(0));
        let navigate = Rc::new(RefCell::new(None::<Navigate>));
        let play = Rc::new(RefCell::new(None::<Play>));

        let grid = Self {
            flow,
            scroller,
            api,
            all_items,
            shown_items,
            navigate,
            play,
        };

        let weak = grid.downgrade();
        grid.scroller
            .vadjustment()
            .connect_value_changed(move |adjustment| {
                if adjustment.value() + adjustment.page_size() + 240.0 >= adjustment.upper() {
                    if let Some(grid) = weak.upgrade() {
                        grid.append_next_batch();
                    }
                }
            });

        grid
    }

    pub(crate) fn downgrade(&self) -> WeakLazyCardGrid {
        WeakLazyCardGrid {
            flow: self.flow.downgrade(),
            scroller: self.scroller.downgrade(),
            api: self.api.clone(),
            all_items: Rc::downgrade(&self.all_items),
            shown_items: Rc::downgrade(&self.shown_items),
            navigate: Rc::downgrade(&self.navigate),
            play: Rc::downgrade(&self.play),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.play.borrow_mut() = Some(cb);
    }

    pub fn clear(&self) {
        for child in crate::ui::children(&self.flow) {
            self.flow.remove(&child);
        }
        self.all_items.borrow_mut().clear();
        self.shown_items.set(0);
    }

    pub fn set_items(&self, items: Vec<BaseItemDto>) {
        self.clear();
        *self.all_items.borrow_mut() = items;
        self.append_next_batch();
    }

    /// Replace the grid items only when the item list or rendered metadata changed,
    /// avoiding full widget teardown on unchanged background refreshes.
    pub fn set_items_if_changed(&self, items: Vec<BaseItemDto>) -> bool {
        let unchanged = {
            let current = self.all_items.borrow();
            crate::api::models::items_content_eq(&current, &items)
                && (items.is_empty() || self.shown_items.get() > 0)
        };
        if unchanged {
            return false;
        }
        self.set_items(items);
        true
    }

    pub fn append_next_batch(&self) {
        let start = self.shown_items.get();
        let items = self.all_items.borrow();
        if start >= items.len() {
            return;
        }
        let columns = if self.flow.width() > 0 {
            ((self.flow.width() + 16) / (card::CARD_WIDTH + 16)).max(1) as usize
        } else {
            4
        };
        let end = (start + columns * 8).min(items.len());
        let batch = items[start..end].to_vec();
        drop(items);

        let navigate = self.navigate.borrow().clone();
        let play = self.play.borrow().clone();
        for item in batch {
            if item.id.is_none()
                || !matches!(
                    item.item_type(),
                    "Movie" | "Series" | "Video" | "MusicVideo" | "BoxSet"
                )
            {
                continue;
            }
            let card = card::build(
                &self.api,
                &item,
                card::CARD_WIDTH,
                false,
                navigate.clone(),
                play.clone(),
            );
            self.flow.append(&card);
        }
        self.shown_items.set(end);
    }
}

#[derive(Clone)]
pub(crate) struct WeakLazyCardGrid {
    flow: adw::glib::WeakRef<gtk::FlowBox>,
    scroller: adw::glib::WeakRef<gtk::ScrolledWindow>,
    api: Api,
    all_items: std::rc::Weak<RefCell<Vec<BaseItemDto>>>,
    shown_items: std::rc::Weak<Cell<usize>>,
    navigate: std::rc::Weak<RefCell<Option<Navigate>>>,
    play: std::rc::Weak<RefCell<Option<Play>>>,
}

impl WeakLazyCardGrid {
    pub fn upgrade(&self) -> Option<LazyCardGrid> {
        Some(LazyCardGrid {
            flow: self.flow.upgrade()?,
            scroller: self.scroller.upgrade()?,
            api: self.api.clone(),
            all_items: self.all_items.upgrade()?,
            shown_items: self.shown_items.upgrade()?,
            navigate: self.navigate.upgrade()?,
            play: self.play.upgrade()?,
        })
    }
}

pub struct LibraryView {
    pub widget: gtk::Box,
    api: Api,
    grid: LazyCardGrid,
    spinner: gtk::Spinner,
    title: gtk::Label,
    count: gtk::Label,
    cache_slot: Rc<TaskSlot>,
    load_slot: TaskSlot,
    loaded_target: Rc<RefCell<Option<(u64, String)>>>,
    in_flight_target: Rc<RefCell<Option<(u64, String)>>>,
    active_parent: Rc<RefCell<Option<String>>>,
}

impl LibraryView {
    pub fn new(api: Api, editorial: bool) -> Self {
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.add_css_class("title-1");
        title.add_css_class("heading");
        let count = gtk::Label::new(None);
        let heading = if editorial {
            count.set_xalign(0.0);
            count.set_valign(gtk::Align::Baseline);
            count.add_css_class("library-count-badge");
            count.add_css_class("numeric");
            gtk::Box::new(gtk::Orientation::Horizontal, 10)
        } else {
            title.set_hexpand(true);
            count.set_xalign(1.0);
            count.set_valign(gtk::Align::Center);
            count.add_css_class("dim-label");
            gtk::Box::new(gtk::Orientation::Horizontal, 12)
        };
        heading.append(&title);
        heading.append(&count);

        let spinner = gtk::Spinner::new();
        spinner.set_halign(gtk::Align::Start);

        let grid = LazyCardGrid::new(api.clone(), editorial);

        let page = gtk::Box::new(gtk::Orientation::Vertical, if editorial { 16 } else { 12 });
        if editorial {
            page.set_margin_top(72);
            page.set_margin_bottom(24);
            page.set_margin_start(44);
            page.set_margin_end(44);
            page.set_hexpand(true);
        } else {
            page.set_margin_top(16);
            page.set_margin_bottom(16);
            page.set_margin_start(16);
            page.set_margin_end(16);
        }
        page.set_vexpand(true);
        page.append(&heading);
        page.append(&spinner);
        page.append(&grid.scroller);

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        if editorial {
            widget.append(&page);
        } else {
            let clamp = adw::Clamp::new();
            clamp.set_maximum_size(1500);
            clamp.set_tightening_threshold(1100);
            clamp.set_child(Some(&page));
            widget.append(&clamp);
        }

        LibraryView {
            widget,
            api,
            grid,
            spinner,
            title,
            count,
            cache_slot: Rc::new(TaskSlot::new()),
            load_slot: TaskSlot::new(),
            loaded_target: Rc::new(RefCell::new(None)),
            in_flight_target: Rc::new(RefCell::new(None)),
            active_parent: Rc::new(RefCell::new(None)),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        self.grid.set_open_item(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        self.grid.set_play_item(cb);
    }

    pub fn load(&self, parent_id: &str, title: &str) {
        let session_gen = self.api.generation();
        let target = (session_gen, parent_id.to_string());
        if self.loaded_target.borrow().as_ref() == Some(&target)
            || self.in_flight_target.borrow().as_ref() == Some(&target)
        {
            self.title.set_text(title);
            return;
        }

        let same_parent = self.active_parent.borrow().as_deref() == Some(parent_id);
        *self.loaded_target.borrow_mut() = None;
        *self.active_parent.borrow_mut() = Some(parent_id.to_string());
        self.title.set_text(title);
        if !same_parent {
            self.grid.clear();
            self.count.set_text("");
        }

        self.reload_from_cache(parent_id, title);
        self.load_items(parent_id, title, true, SyncMode::Incremental);
    }

    /// Re-render the visible library from SQLite without issuing a full library fetch.
    pub fn reload_from_cache(&self, parent_id: &str, title: &str) {
        self.title.set_text(title);
        *self.active_parent.borrow_mut() = Some(parent_id.to_string());
        let parent_for_cache = parent_id.to_string();
        let grid_weak = self.grid.downgrade();
        let count_weak = self.count.downgrade();
        self.cache_slot.spawn_with(
            &self.api,
            move |_, session, _| async move {
                let scope = CacheScope::from_session(&session)?;
                let key = format!("library:{parent_for_cache}");
                cache::with_store(move |s| s.get_collection(&scope, &key))
                    .await
                    .flatten()
            },
            move |_, cached| {
                let Some(snapshot) = cached else {
                    return;
                };
                if let Some(count) = count_weak.upgrade() {
                    count.set_text(&format!("{} items", snapshot.total));
                }
                if let Some(grid) = grid_weak.upgrade() {
                    grid.set_items_if_changed(snapshot.items);
                }
            },
        );
    }

    pub fn is_loading(&self) -> bool {
        self.in_flight_target.borrow().is_some()
    }

    /// Incrementally refresh a library via `MinDateLastSaved` after content changes.
    pub fn refresh(&self, parent_id: &str, title: &str) {
        self.refresh_with_mode(parent_id, title, SyncMode::Incremental);
    }

    /// Perform a full library reconciliation (e.g. explicit Resync button) to pick up
    /// server-side deletions and external watched-state updates.
    pub fn refresh_full(&self, parent_id: &str, title: &str) {
        self.refresh_with_mode(parent_id, title, SyncMode::FullReconcile);
    }

    fn refresh_with_mode(&self, parent_id: &str, title: &str, mode: SyncMode) {
        *self.loaded_target.borrow_mut() = None;
        let same_parent = self.active_parent.borrow().as_deref() == Some(parent_id);
        *self.active_parent.borrow_mut() = Some(parent_id.to_string());
        self.load_items(parent_id, title, same_parent, mode);
    }

    /// Mark cached data stale without removing the cards currently on screen.
    pub fn invalidate(&self) {
        *self.loaded_target.borrow_mut() = None;
        *self.in_flight_target.borrow_mut() = None;
        self.cache_slot.cancel();
        self.load_slot.cancel();
        self.spinner.stop();
    }

    fn load_items(&self, parent_id: &str, title: &str, keep_existing: bool, mode: SyncMode) {
        self.title.set_text(title);
        if !keep_existing {
            self.grid.clear();
            self.count.set_text("");
        }

        self.spinner.start();
        *self.in_flight_target.borrow_mut() = Some((self.api.generation(), parent_id.to_string()));

        let parent_id = parent_id.to_string();
        let grid_weak = self.grid.downgrade();
        let spinner_weak = self.spinner.downgrade();
        let count_weak = self.count.downgrade();
        let cache_slot_weak = Rc::downgrade(&self.cache_slot);
        let loaded_target_weak = Rc::downgrade(&self.loaded_target);
        let in_flight_target_weak = Rc::downgrade(&self.in_flight_target);

        let fetch_parent_id = parent_id.clone();
        self.load_slot.spawn_with(
            &self.api,
            move |api, session, generation| async move {
                if let Some(scope) = CacheScope::from_session(&session) {
                    let outcome = cache::sync_library(
                        &api,
                        &session,
                        generation,
                        &scope,
                        &fetch_parent_id,
                        mode,
                    )
                    .await?;
                    Ok::<_, anyhow::Error>((outcome.items, outcome.total))
                } else {
                    api.items_with_total(
                        Some(&fetch_parent_id),
                        crate::api::models::LIBRARY_BROWSE_ITEM_TYPES,
                        true,
                        Some("SortName"),
                        Some("Ascending"),
                        None,
                        None,
                        Some(200),
                    )
                    .await
                }
            },
            move |guard, result| {
                if let Some(in_flight) = in_flight_target_weak.upgrade() {
                    *in_flight.borrow_mut() = None;
                }
                if let Some(spinner) = spinner_weak.upgrade() {
                    spinner.stop();
                }
                let Ok((items, total)) = result else {
                    return;
                };
                if let Some(cache_slot) = cache_slot_weak.upgrade() {
                    cache_slot.cancel();
                }
                if let Some(count) = count_weak.upgrade() {
                    count.set_text(&format!("{total} items"));
                }
                if let Some(grid) = grid_weak.upgrade() {
                    grid.set_items_if_changed(items);
                }
                if let Some(loaded) = loaded_target_weak.upgrade() {
                    *loaded.borrow_mut() = Some((guard.session_generation(), parent_id));
                }
            },
        );
    }
}
