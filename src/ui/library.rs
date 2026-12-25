use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use adw::{gio, glib, gtk, gtk::prelude::*};

use crate::api::models::BaseItemDto;
use crate::api::{Api, ItemsQuery};
use crate::ui::cache::{self, CacheScope};
use crate::ui::card::PortraitCardCell;
use crate::ui::task::TaskSlot;
use crate::ui::virtual_list::make_virtual_grid;
use crate::ui::{card, runtime, Navigate, Play};

const LIBRARY_PAGE_SIZE: u32 = 100;
const NEAR_END_THRESHOLD_PX: f64 = 480.0;

struct LazyCardGridInner {
    scroller: gtk::ScrolledWindow,
    store: gio::ListStore,
    navigate: Rc<RefCell<Option<Navigate>>>,
    play: Rc<RefCell<Option<Play>>>,
    on_near_end: RefCell<Option<Rc<dyn Fn()>>>,
}

#[derive(Clone)]
pub(crate) struct LazyCardGrid {
    pub scroller: gtk::ScrolledWindow,
    inner: Rc<LazyCardGridInner>,
}

#[derive(Clone)]
pub(crate) struct WeakLazyCardGrid(Weak<LazyCardGridInner>);

impl WeakLazyCardGrid {
    pub fn upgrade(&self) -> Option<LazyCardGrid> {
        let inner = self.0.upgrade()?;
        Some(LazyCardGrid {
            scroller: inner.scroller.clone(),
            inner,
        })
    }
}

impl LazyCardGrid {
    pub fn new(api: Api, editorial: bool) -> Self {
        let navigate: Rc<RefCell<Option<Navigate>>> = Default::default();
        let play: Rc<RefCell<Option<Play>>> = Default::default();

        let (grid, store, _) = make_virtual_grid::<Arc<BaseItemDto>, PortraitCardCell>(
            {
                let (navigate, play) = (navigate.clone(), play.clone());
                move || {
                    let cell = PortraitCardCell::new(
                        card::CARD_WIDTH,
                        editorial,
                        navigate.clone(),
                        play.clone(),
                    );
                    (cell.widget().clone().upcast(), cell)
                }
            },
            {
                let (navigate, play) = (navigate.clone(), play.clone());
                move |cell, item| {
                    cell.bind(
                        &api,
                        item.as_ref(),
                        card::CARD_WIDTH,
                        navigate.borrow().is_some(),
                        play.borrow().is_some(),
                    );
                }
            },
            PortraitCardCell::unbind,
        );
        grid.set_max_columns(4);
        grid.set_hexpand(true);
        grid.set_vexpand(true);
        grid.add_css_class("card-grid");
        if editorial {
            grid.add_css_class("card-grid-editorial");
        }

        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.set_child(Some(&grid));
        scroller.set_hexpand(true);
        scroller.set_vexpand(true);

        // Keep `max_columns` synced to viewport width so GTK4's cell pool stays
        // proportional to visible columns rather than an arbitrary upper cap.
        let grid_w = grid.downgrade();
        scroller
            .hadjustment()
            .connect_page_size_notify(move |hadj| {
                let width = hadj.page_size().round() as i32;
                if width > 0 {
                    if let Some(grid) = grid_w.upgrade() {
                        let cols = (width / (card::CARD_WIDTH + 16)).clamp(1, 20) as u32;
                        if grid.max_columns() != cols {
                            grid.set_max_columns(cols);
                        }
                    }
                }
            });

        let inner = Rc::new(LazyCardGridInner {
            scroller: scroller.clone(),
            store,
            navigate,
            play,
            on_near_end: RefCell::new(None),
        });
        let weak = Rc::downgrade(&inner);
        scroller.vadjustment().connect_value_changed(move |adj| {
            if adj.upper() > 0.0
                && adj.value() + adj.page_size() + NEAR_END_THRESHOLD_PX >= adj.upper()
            {
                if let Some(inner) = weak.upgrade().filter(|i| i.store.n_items() > 0) {
                    let cb = inner.on_near_end.borrow().clone();
                    if let Some(cb) = cb {
                        cb();
                    }
                }
            }
        });
        Self { scroller, inner }
    }

    pub(crate) fn downgrade(&self) -> WeakLazyCardGrid {
        WeakLazyCardGrid(Rc::downgrade(&self.inner))
    }
    pub fn set_open_item(&self, cb: Navigate) {
        *self.inner.navigate.borrow_mut() = Some(cb);
    }
    pub fn set_play_item(&self, cb: Play) {
        *self.inner.play.borrow_mut() = Some(cb);
    }
    pub fn set_on_near_end(&self, cb: Rc<dyn Fn()>) {
        *self.inner.on_near_end.borrow_mut() = Some(cb);
    }
    pub fn is_near_end(&self) -> bool {
        let adj = self.scroller.vadjustment();
        adj.upper() <= 0.0 || adj.value() + adj.page_size() + NEAR_END_THRESHOLD_PX >= adj.upper()
    }
    pub fn clear(&self) {
        self.inner.store.remove_all();
        self.scroller.vadjustment().set_value(0.0);
    }
    pub fn set_items(&self, items: Vec<BaseItemDto>) {
        let objects = wrap_card_items(items);
        self.inner
            .store
            .splice(0, self.inner.store.n_items(), &objects);
    }
    pub fn set_items_if_changed(&self, items: Vec<BaseItemDto>) {
        let incoming_ids: Vec<_> = items.iter().map(|i| i.id.as_deref()).collect();
        let existing_count = self.inner.store.n_items();
        if existing_count as usize == incoming_ids.len() {
            let mut same = true;
            for (idx, exp) in incoming_ids.iter().enumerate() {
                let obj = self.inner.store.item(idx as u32);
                let id_match = obj
                    .and_downcast_ref::<glib::BoxedAnyObject>()
                    .is_some_and(|b| b.borrow::<BaseItemDto>().id.as_deref() == *exp);
                if !id_match {
                    same = false;
                    break;
                }
            }
            if same {
                return;
            }
        }
        self.set_items(items);
    }
    pub fn append_items(&self, items: Vec<BaseItemDto>) {
        let objects = wrap_card_items(items);
        if !objects.is_empty() {
            self.inner
                .store
                .splice(self.inner.store.n_items(), 0, &objects);
        }
    }
}

fn wrap_card_items(items: Vec<BaseItemDto>) -> Vec<glib::BoxedAnyObject> {
    items
        .into_iter()
        .filter(|i| {
            i.id.is_some()
                && matches!(
                    i.item_type(),
                    "Movie" | "Series" | "Video" | "MusicVideo" | "BoxSet"
                )
        })
        .map(|i| glib::BoxedAnyObject::new(Arc::new(i)))
        .collect()
}

#[derive(Default)]
struct PaginationState {
    parent_id: Option<String>,
    session_gen: u64,
    next_start: u32,
    has_more: bool,
    loading_more: bool,
}

#[derive(Clone)]
struct LibraryPager {
    api: Api,
    grid: WeakLazyCardGrid,
    count: glib::WeakRef<gtk::Label>,
    page_slot: Weak<TaskSlot>,
    state: Weak<RefCell<PaginationState>>,
}

impl LibraryPager {
    fn apply_page(
        &self,
        is_first: bool,
        parent_id: &str,
        session_gen: u64,
        items: Vec<BaseItemDto>,
        total: usize,
    ) {
        let raw_count = items.len();
        let has_more = {
            let Some(state) = self.state.upgrade() else {
                return;
            };
            let mut s = state.borrow_mut();
            if is_first {
                *s = PaginationState {
                    parent_id: Some(parent_id.to_string()),
                    session_gen,
                    next_start: raw_count as u32,
                    has_more: raw_count > 0 && raw_count < total,
                    loading_more: false,
                };
            } else {
                s.loading_more = false;
                if s.session_gen != session_gen || s.parent_id.as_deref() != Some(parent_id) {
                    return;
                }
                s.next_start = s.next_start.saturating_add(raw_count as u32);
                s.has_more = raw_count > 0 && (s.next_start as usize) < total;
            }
            s.has_more
        };
        if let Some(count) = self.count.upgrade() {
            count.set_text(&format!("{total} items"));
        }
        if let Some(grid) = self.grid.upgrade() {
            if is_first {
                grid.set_items(items);
            } else {
                grid.append_items(items);
            }
        }
        if has_more {
            let pager = self.clone();
            glib::idle_add_local_once(move || {
                if pager.grid.upgrade().is_some_and(|g| g.is_near_end()) {
                    pager.load_next();
                }
            });
        }
    }

    fn load_next(&self) {
        let (Some(slot), Some(state)) = (self.page_slot.upgrade(), self.state.upgrade()) else {
            return;
        };
        let (parent_id, start_index) = {
            let mut s = state.borrow_mut();
            if !s.has_more || s.loading_more || s.session_gen != self.api.generation() {
                return;
            }
            let Some(id) = s.parent_id.clone() else {
                return;
            };
            s.loading_more = true;
            (id, s.next_start)
        };
        let (fetch_id, pager) = (parent_id.clone(), self.clone());
        slot.spawn_with(
            &self.api,
            move |api, _, _| async move { fetch_library_page(&api, &fetch_id, start_index).await },
            move |guard, result| match result {
                Ok((items, total)) => {
                    pager.apply_page(false, &parent_id, guard.session_generation(), items, total);
                }
                Err(_) => {
                    if let Some(state) = pager.state.upgrade() {
                        state.borrow_mut().loading_more = false;
                    }
                }
            },
        );
    }
}

async fn fetch_library_page(
    api: &Api,
    parent_id: &str,
    start_index: u32,
) -> anyhow::Result<(Vec<BaseItemDto>, usize)> {
    api.query_items_with_total(&ItemsQuery {
        parent_id: Some(parent_id),
        item_types: crate::api::models::LIBRARY_BROWSE_ITEM_TYPES,
        recursive: true,
        sort_by: Some("SortName"),
        sort_order: Some("Ascending"),
        start_index: Some(start_index),
        limit: Some(LIBRARY_PAGE_SIZE),
        ..Default::default()
    })
    .await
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
    page_slot: Rc<TaskSlot>,
    pagination: Rc<RefCell<PaginationState>>,
    pager: LibraryPager,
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

        let page_slot = Rc::new(TaskSlot::new());
        let pagination = Rc::new(RefCell::new(PaginationState::default()));
        let pager = LibraryPager {
            api: api.clone(),
            grid: grid.downgrade(),
            count: count.downgrade(),
            page_slot: Rc::downgrade(&page_slot),
            state: Rc::downgrade(&pagination),
        };
        grid.set_on_near_end({
            let pager = pager.clone();
            Rc::new(move || pager.load_next())
        });

        LibraryView {
            widget,
            api,
            grid,
            spinner,
            title,
            count,
            cache_slot: Rc::new(TaskSlot::new()),
            load_slot: TaskSlot::new(),
            page_slot,
            pagination,
            pager,
            loaded_target: Default::default(),
            in_flight_target: Default::default(),
            active_parent: Default::default(),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        self.grid.set_open_item(cb);
    }
    pub fn set_play_item(&self, cb: Play) {
        self.grid.set_play_item(cb);
    }

    pub fn load(&self, parent_id: &str, title: &str) {
        let target = (self.api.generation(), parent_id.to_string());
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

        let parent_for_cache = parent_id.to_string();
        let pager = self.pager.clone();
        self.cache_slot.spawn_with(
            &self.api,
            move |_, session, _| async move {
                let scope = CacheScope::from_session(&session)?;
                let key = format!("library:{parent_for_cache}");
                cache::with_store(move |s| s.get_collection(&scope, &key))
                    .await
                    .flatten()
                    .map(|snap| snap.items)
            },
            move |_, cached| {
                let Some(items) = cached else { return };
                if let Some(count) = pager.count.upgrade() {
                    count.set_text(&format!("{} items", items.len()));
                }
                if let Some(grid) = pager.grid.upgrade() {
                    grid.set_items(items);
                }
            },
        );
        self.load_items(parent_id, title, true, cache::SyncMode::Incremental);
    }

    pub fn refresh(&self, parent_id: &str, title: &str) {
        self.refresh_with_mode(parent_id, title, cache::SyncMode::Incremental);
    }

    pub fn refresh_full(&self, parent_id: &str, title: &str) {
        self.refresh_with_mode(parent_id, title, cache::SyncMode::FullReconcile);
    }

    fn refresh_with_mode(&self, parent_id: &str, title: &str, mode: cache::SyncMode) {
        *self.loaded_target.borrow_mut() = None;
        let same_parent = self.active_parent.borrow().as_deref() == Some(parent_id);
        *self.active_parent.borrow_mut() = Some(parent_id.to_string());
        self.load_items(parent_id, title, same_parent, mode);
    }

    pub fn invalidate(&self) {
        *self.loaded_target.borrow_mut() = None;
        *self.in_flight_target.borrow_mut() = None;
        *self.pagination.borrow_mut() = PaginationState::default();
        self.cache_slot.cancel();
        self.load_slot.cancel();
        self.page_slot.cancel();
        self.spinner.stop();
    }

    fn load_items(&self, parent_id: &str, title: &str, keep_existing: bool, mode: cache::SyncMode) {
        self.title.set_text(title);
        self.page_slot.cancel();
        *self.pagination.borrow_mut() = PaginationState::default();
        if !keep_existing {
            self.grid.clear();
            self.count.set_text("");
        }

        self.spinner.start();
        *self.in_flight_target.borrow_mut() = Some((self.api.generation(), parent_id.to_string()));

        let parent_id = parent_id.to_string();
        let pager = self.pager.clone();
        let spinner_w = self.spinner.downgrade();
        let cache_slot_w = Rc::downgrade(&self.cache_slot);
        let loaded_w = Rc::downgrade(&self.loaded_target);
        let in_flight_w = Rc::downgrade(&self.in_flight_target);
        let fetch_id = parent_id.clone();

        self.load_slot.spawn_with(
            &self.api,
            move |api, session, gen| async move {
                if let Some(scope) = CacheScope::from_session(&session) {
                    let pid = fetch_id.clone();
                    let sc = scope.clone();
                    let use_sync = matches!(mode, cache::SyncMode::FullReconcile)
                        || cache::with_store(move |s| s.has_fresh_library_high_water(&sc, &pid))
                            .await
                            .unwrap_or(false);
                    if use_sync {
                        if let Ok(outcome) =
                            cache::sync_library(&api, &session, gen, &scope, &fetch_id, mode).await
                        {
                            return Ok((outcome.items, outcome.total, true));
                        }
                    }
                }
                let (items, total) = fetch_library_page(&api, &fetch_id, 0).await?;
                Ok::<_, anyhow::Error>((items, total, false))
            },
            move |guard, result| {
                if let Some(slot) = in_flight_w.upgrade() {
                    *slot.borrow_mut() = None;
                }
                if let Some(spinner) = spinner_w.upgrade() {
                    spinner.stop();
                }
                let Ok((items, total, used_delta_sync)) = result else {
                    return;
                };
                if let Some(slot) = cache_slot_w.upgrade() {
                    slot.cancel();
                }
                if !used_delta_sync {
                    if let Some(scope) = CacheScope::from_session(guard.session()) {
                        let (cached, cache_id) = (items.clone(), parent_id.clone());
                        runtime().spawn(async move {
                            let key = format!("library:{cache_id}");
                            let _ = cache::with_store(move |s| {
                                s.save_bundle(&scope, &cached, &[(&key, &cached)])
                            })
                            .await;
                        });
                    }
                }
                pager.apply_page(true, &parent_id, guard.session_generation(), items, total);
                if let Some(loaded) = loaded_w.upgrade() {
                    *loaded.borrow_mut() = Some((guard.session_generation(), parent_id));
                }
            },
        );
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::api::session_contract_tests::{read_request, respond};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    fn settle(ms: u64) {
        let ctx = glib::MainContext::default();
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            while ctx.pending() {
                ctx.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn library_view_virtualizes_cards_and_paginates_across_start_index() {
        adw::init().unwrap();
        let listener = runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen_starts: Arc<std::sync::Mutex<Vec<u32>>> = Default::default();
        let server = runtime().spawn({
            let seen = seen_starts.clone();
            async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let seen = seen.clone();
                    runtime().spawn(async move {
                        let req = read_request(&mut socket).await;
                        let url =
                            reqwest::Url::parse(&format!("http://test{}", req.target)).unwrap();
                        if url.path() != "/Users/user-1/Items" {
                            respond(&mut socket, "{}").await;
                            return;
                        }
                        let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
                        let start: u32 = q
                            .get("StartIndex")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let limit: u32 = q.get("Limit").and_then(|s| s.parse().ok()).unwrap_or(100);
                        seen.lock().unwrap().push(start);
                        let items: Vec<_> = (start..(start + limit).min(350))
                            .map(|i| serde_json::json!({
                                "Id": format!("m-{i}"),
                                "Name": format!("Long Movie Title #{i} That Must Not Widen Card"),
                                "Type": "Movie",
                                "ProductionYear": 2024
                            }))
                            .collect();
                        respond(
                            &mut socket,
                            &serde_json::json!({"Items": items, "TotalRecordCount": 350})
                                .to_string(),
                        )
                        .await;
                    });
                }
            }
        });

        let (api, _) = Api::new(crate::api::Client::new(&base, "test".into()));
        let mut s = api.snapshot();
        (s.user_id, s.token) = (Some("user-1".into()), Some("tok-1".into()));
        api.set_session(s);

        let view = LibraryView::new(api, false);
        let window = gtk::Window::builder()
            .default_width(1280)
            .default_height(800)
            .child(&view.widget)
            .build();
        window.present();
        settle(60);
        window.allocate(1280, 800, -1, None);

        let deadline = Instant::now() + Duration::from_secs(5);
        view.load("movies-lib", "Movies");
        while (view.grid.inner.store.n_items() as usize) < 350 && Instant::now() < deadline {
            window.allocate(1280, 800, -1, None);
            let vadj = view.grid.scroller.vadjustment();
            vadj.set_value((vadj.upper() - vadj.page_size()).max(0.0));
            settle(25);
        }
        window.allocate(1280, 800, -1, None);
        settle(80);

        assert_eq!(view.grid.inner.store.n_items(), 350);
        assert_eq!(view.count.text(), "350 items");
        assert_eq!(*seen_starts.lock().unwrap(), vec![0, 100, 200, 300]);

        let grid_view = view.grid.scroller.child().unwrap();
        let cards: Vec<_> = crate::ui::children(&grid_view)
            .into_iter()
            .filter_map(|c| c.first_child())
            .collect();
        assert!(cards.len() <= 220, "realized cards: {}", cards.len());
        let visible: Vec<_> = cards.iter().filter(|c| c.width() > 0).collect();
        assert!(visible.len() >= 6);
        assert!(visible.iter().all(|c| c.width() == card::CARD_WIDTH));

        server.abort();
        window.close();
    }
}
