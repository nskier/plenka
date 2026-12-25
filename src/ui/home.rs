use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;

use adw::gtk::prelude::*;
use adw::{glib, gtk};

use crate::api::models::{items_content_eq, BaseItemDto};
use crate::api::{Api, Session};
use crate::ui::cache::{self, CacheScope};
use crate::ui::card::{self, CardAspect, CardImageSource, CardOptions};
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::task::{TaskGroupWeak, TaskGuard, TaskSlot};
use crate::ui::{runtime, Navigate, Play};

pub const CONTINUE_SECTION: &str = "continue-watching";
pub const NEXT_SECTION: &str = "next-up";

enum HomeViewInner {
    Clean(crate::ui::clean::home::HomeView),
    Editorial(crate::ui::editorial::home::HomeView),
}

pub struct HomeView {
    pub widget: gtk::Box,
    inner: HomeViewInner,
}

impl HomeView {
    pub fn new(api: Api, editorial: bool) -> Self {
        if editorial {
            let view = crate::ui::editorial::home::HomeView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: HomeViewInner::Editorial(view),
            }
        } else {
            let view = crate::ui::clean::home::HomeView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: HomeViewInner::Clean(view),
            }
        }
    }

    pub fn palette_page(&self) -> Option<&MediaPage> {
        match &self.inner {
            HomeViewInner::Clean(_) => None,
            HomeViewInner::Editorial(view) => Some(view.page()),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_open_item(cb),
            HomeViewInner::Editorial(view) => view.set_open_item(cb),
        }
    }

    pub fn set_play_item(&self, cb: Play) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_play_item(cb),
            HomeViewInner::Editorial(view) => view.set_play_item(cb),
        }
    }

    pub fn set_section_preferences(&self, order: Vec<String>, hidden: Vec<String>) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_section_preferences(order, hidden),
            HomeViewInner::Editorial(view) => view.set_section_preferences(order, hidden),
        }
    }

    pub fn set_use_episode_images(&self, enabled: bool) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_use_episode_images(enabled),
            HomeViewInner::Editorial(view) => view.set_use_episode_images(enabled),
        }
    }

    pub fn refresh(&self) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh(),
            HomeViewInner::Editorial(view) => view.refresh(),
        }
    }

    pub fn refresh_user_data_shelves(&self) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh_user_data_shelves(),
            HomeViewInner::Editorial(view) => view.refresh_user_data_shelves(),
        }
    }

    pub fn refresh_with_views(&self, views: Option<Vec<BaseItemDto>>) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh_with_views(views),
            HomeViewInner::Editorial(view) => view.refresh_with_views(views),
        }
    }

    pub fn refresh_latest_shelves(&self, views: Option<Vec<BaseItemDto>>) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh_latest_shelves(views),
            HomeViewInner::Editorial(view) => view.refresh_latest_shelves(views),
        }
    }

    pub fn clear(&self) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.clear(),
            HomeViewInner::Editorial(view) => view.clear(),
        }
    }
}

pub(crate) type ShelfFactory = fn(&gtk::Box, &str, &str, bool, i32) -> Shelf;

#[derive(Clone)]
pub(crate) struct HomeLayoutState {
    pub sections: gtk::Box,
    pub order: Rc<RefCell<Vec<String>>>,
    pub hidden: Rc<RefCell<Vec<String>>>,
    pub has_cards: Rc<RefCell<HashMap<String, bool>>>,
    pub rendered_items: Rc<RefCell<HashMap<String, Vec<BaseItemDto>>>>,
    pub latest_shelves: Rc<RefCell<HashMap<String, Shelf>>>,
    pub navigate: Rc<RefCell<Option<Navigate>>>,
    pub play: Rc<RefCell<Option<Play>>>,
    pub use_episode_images: Rc<Cell<bool>>,
    make_shelf: ShelfFactory,
}

impl HomeLayoutState {
    pub(crate) fn new(sections: gtk::Box, make_shelf: ShelfFactory) -> Self {
        Self {
            sections,
            order: Rc::new(RefCell::new(Vec::new())),
            hidden: Rc::new(RefCell::new(Vec::new())),
            has_cards: Rc::new(RefCell::new(HashMap::new())),
            rendered_items: Rc::new(RefCell::new(HashMap::new())),
            latest_shelves: Rc::new(RefCell::new(HashMap::new())),
            navigate: Rc::new(RefCell::new(None)),
            play: Rc::new(RefCell::new(None)),
            use_episode_images: Rc::new(Cell::new(false)),
            make_shelf,
        }
    }

    pub(crate) fn apply(&self) {
        let children = crate::ui::children(&self.sections);
        let order = self.order.borrow();
        let ordered =
            crate::ui::order_by_saved(children, &order, |child, id| child.widget_name() == id);
        let hidden = self.hidden.borrow();
        let has_cards = self.has_cards.borrow();
        let mut prev: Option<gtk::Widget> = None;
        for child in ordered {
            let name = child.widget_name();
            let is_hidden = hidden.iter().any(|id| id == name.as_str());
            let populated = has_cards.get(name.as_str()).copied().unwrap_or(false);
            child.set_visible(!is_hidden && populated);
            self.sections.reorder_child_after(&child, prev.as_ref());
            prev = Some(child);
        }
    }

    pub(crate) fn set_populated(&self, key: &str, populated: bool) {
        self.has_cards
            .borrow_mut()
            .insert(key.to_string(), populated);
    }

    pub(crate) fn ensure_latest_shelf(
        &self,
        key: &str,
        title: &str,
        min_height: i32,
    ) -> ShelfHandles {
        let mut shelves = self.latest_shelves.borrow_mut();
        let shelf = shelves
            .entry(key.to_string())
            .or_insert_with(|| (self.make_shelf)(&self.sections, key, title, true, min_height));
        shelf.handles(self)
    }

    pub(crate) fn prune_latest_except(&self, keep: &HashSet<String>) {
        let mut shelves = self.latest_shelves.borrow_mut();
        let mut has_cards = self.has_cards.borrow_mut();
        let mut rendered = self.rendered_items.borrow_mut();
        shelves.retain(|key, shelf| {
            if keep.contains(key) {
                true
            } else {
                has_cards.remove(key);
                rendered.remove(key);
                self.sections.remove(&shelf.section);
                false
            }
        });
    }

    pub(crate) fn remove_latest(&self) {
        self.prune_latest_except(&HashSet::new());
    }
}

#[derive(Clone)]
pub(crate) struct Shelf {
    pub section: gtk::Box,
    pub cards: gtk::Box,
    pub spinner: gtk::Spinner,
    pub key: String,
}

#[derive(Clone)]
pub(crate) struct ShelfHandles {
    pub section: gtk::Box,
    pub cards: gtk::Box,
    pub spinner: gtk::Spinner,
    pub key: String,
    pub layout: HomeLayoutState,
}

impl Shelf {
    pub(crate) fn handles(&self, layout: &HomeLayoutState) -> ShelfHandles {
        ShelfHandles {
            section: self.section.clone(),
            cards: self.cards.clone(),
            spinner: self.spinner.clone(),
            key: self.key.clone(),
            layout: layout.clone(),
        }
    }
}

impl ShelfHandles {
    pub(crate) fn start_loading(&self) {
        self.spinner.start();
        self.spinner.set_visible(true);
    }

    pub(crate) fn fill(&self, cards: impl Iterator<Item = gtk::Box>) {
        for child in crate::ui::children(&self.cards) {
            self.cards.remove(&child);
        }
        let mut count = 0usize;
        for card in cards {
            self.cards.append(&card);
            count += 1;
        }
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.layout.set_populated(&self.key, count > 0);
        self.section.set_visible(count > 0);
    }

    pub(crate) fn finish_empty(&self) {
        for child in crate::ui::children(&self.cards) {
            self.cards.remove(&child);
        }
        self.layout.rendered_items.borrow_mut().remove(&self.key);
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.layout.set_populated(&self.key, false);
        self.section.set_visible(false);
    }

    pub(crate) fn stop_spinner(&self) {
        self.spinner.stop();
        self.spinner.set_visible(false);
    }
}

pub(crate) fn populate_landscape_shelf(
    handles: &ShelfHandles,
    api: &Api,
    layout: &HomeLayoutState,
    event: HomeItemsEvent,
    is_continue: bool,
    width: i32,
    episode_sep: &str,
) {
    let items = match resolve_shelf_update(event, &handles.key, &layout.rendered_items) {
        ShelfUpdate::Render(items) => items,
        ShelfUpdate::Clear => {
            handles.finish_empty();
            layout.apply();
            return;
        }
        ShelfUpdate::Keep => {
            handles.stop_spinner();
            layout.apply();
            return;
        }
    };
    let navigate = layout.navigate.borrow().clone();
    let play = layout.play.borrow().clone();
    let use_episode_images = layout.use_episode_images.get();
    handles.fill(items.iter().map(|item| {
        let (title, subtitle) = if is_continue && item.item_type() != "Episode" {
            (
                item.name.clone().unwrap_or_default(),
                item.production_year
                    .map(|y| y.to_string())
                    .unwrap_or_default(),
            )
        } else {
            (
                item.series_name
                    .clone()
                    .unwrap_or_else(|| item.name.clone().unwrap_or_default()),
                format!(
                    "{}{episode_sep}{}",
                    card::episode_label(item),
                    item.name.as_deref().unwrap_or("Episode")
                ),
            )
        };
        card::build_card(CardOptions {
            api,
            item,
            aspect: CardAspect::Landscape,
            width,
            title: &title,
            subtitle: &subtitle,
            show_progress: is_continue,
            track_watched: false,
            navigate: navigate.clone(),
            play: play.clone(),
            image_source: CardImageSource::Landscape { use_episode_images },
        })
        .widget
    }));
    layout.apply();
}

pub(crate) fn scroll_step(scroller: &gtk::ScrolledWindow, forward: bool) {
    let adjustment = scroller.hadjustment();
    let step = (adjustment.page_size() * 0.9).max(200.0);
    let upper = (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
    let value = if forward {
        adjustment.value() + step
    } else {
        adjustment.value() - step
    };
    adjustment.set_value(value.clamp(adjustment.lower(), upper));
}

pub(crate) fn is_movie_or_show_library(view: &BaseItemDto) -> bool {
    matches!(
        view.collection_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "movies" | "tvshows"
    )
}

pub(crate) fn library_item_types(collection_type: Option<&str>) -> &'static [&'static str] {
    match collection_type
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "tvshows" => &["Series"],
        "musicvideos" => &["MusicVideo"],
        "homevideos" | "trailers" => &["Video"],
        "boxsets" | "collections" => &["BoxSet"],
        "movies" => &["Movie"],
        _ => &["Movie", "Series", "Video", "MusicVideo", "BoxSet"],
    }
}

pub(crate) type OnViewsSettled = Rc<dyn Fn(&Api, HashSet<String>)>;
pub(crate) type OnLatestShelfEvent = Rc<dyn Fn(&Api, &str, Option<&BaseItemDto>, bool)>;

#[derive(Clone)]
pub(crate) struct LatestSpotlight {
    pub on_views_settled: OnViewsSettled,
    pub on_shelf_event: OnLatestShelfEvent,
}

pub(crate) fn refresh_latest_shelves(
    slot: &TaskSlot,
    shelf_tasks: &TaskGroupWeak,
    api: &Api,
    layout: &HomeLayoutState,
    (poster_width, min_height): (i32, i32),
    spotlight: Option<LatestSpotlight>,
    known_views: Option<Vec<BaseItemDto>>,
) {
    let spawned: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));
    let apply = {
        let (api_card, layout, shelf_tasks, spotlight) = (
            api.clone(),
            layout.clone(),
            shelf_tasks.clone(),
            spotlight.clone(),
        );
        move |views: Vec<BaseItemDto>, is_fresh: bool| {
            let mut keep = HashSet::new();
            let mut expected_ids = HashSet::new();
            for view in views {
                if !is_movie_or_show_library(&view) {
                    continue;
                }
                let (name, view_id) = (
                    view.name.clone().unwrap_or_default(),
                    view.id.clone().unwrap_or_default(),
                );
                if view_id.is_empty() {
                    continue;
                }
                expected_ids.insert(view_id.clone());
                let key = format!("latest:{view_id}");
                keep.insert(key.clone());
                if !spawned.borrow_mut().insert(view_id.clone()) {
                    continue;
                }
                let handles =
                    layout.ensure_latest_shelf(&key, &format!("Latest {name}"), min_height);
                handles.start_loading();
                let (api_s, layout_s, spotlight_s) =
                    (api_card.clone(), layout.clone(), spotlight.clone());
                let item_types = library_item_types(view.collection_type.as_deref());
                let lid = view_id.clone();
                let shelf_view_id = view_id.clone();
                spawn_group_collection(
                    &shelf_tasks,
                    &api_card,
                    format!("home:latest:{view_id}"),
                    move |api, _, _| async move {
                        api.items(
                            Some(&lid),
                            item_types,
                            true,
                            Some("DateCreated"),
                            Some("Descending"),
                            None,
                            None,
                            Some(15),
                        )
                        .await
                    },
                    move |event| {
                        let is_fresh_event = matches!(event, HomeItemsEvent::Fresh(_));
                        let first_item = match &event {
                            HomeItemsEvent::Cached(items) => items.first().cloned(),
                            HomeItemsEvent::Fresh(Ok(items)) => items.first().cloned(),
                            HomeItemsEvent::Fresh(Err(_)) => None,
                        };
                        if let Some(sp) = &spotlight_s {
                            if is_fresh_event || first_item.is_some() {
                                (sp.on_shelf_event)(
                                    &api_s,
                                    &shelf_view_id,
                                    first_item.as_ref(),
                                    is_fresh_event,
                                );
                            }
                        }
                        let items = match resolve_shelf_update(
                            event,
                            &handles.key,
                            &layout_s.rendered_items,
                        ) {
                            ShelfUpdate::Render(items) => items,
                            ShelfUpdate::Clear => {
                                handles.finish_empty();
                                layout_s.apply();
                                return;
                            }
                            ShelfUpdate::Keep => {
                                handles.stop_spinner();
                                layout_s.apply();
                                return;
                            }
                        };
                        let (navigate, play) = (
                            layout_s.navigate.borrow().clone(),
                            layout_s.play.borrow().clone(),
                        );
                        handles.fill(items.iter().map(|item| {
                            card::build(
                                &api_s,
                                item,
                                poster_width,
                                false,
                                navigate.clone(),
                                play.clone(),
                            )
                        }));
                        layout_s.apply();
                    },
                );
            }
            if is_fresh {
                if let Some(sp) = &spotlight {
                    (sp.on_views_settled)(&api_card, expected_ids);
                }
                layout.prune_latest_except(&keep);
                layout.apply();
            }
        }
    };
    if let Some(views) = known_views {
        slot.cancel();
        apply(views, true);
        return;
    }
    let api_err = api.clone();
    spawn_slot_collection(
        slot,
        api,
        "home:views",
        |api, _, _| async move { api.views().await },
        move |event| {
            let (views, is_fresh) = match event {
                HomeItemsEvent::Cached(v) => (v, false),
                HomeItemsEvent::Fresh(Ok(v)) => (v, true),
                HomeItemsEvent::Fresh(Err(_)) => {
                    if let Some(sp) = &spotlight {
                        (sp.on_views_settled)(&api_err, HashSet::new());
                    }
                    return;
                }
            };
            apply(views, is_fresh);
        },
    );
}

pub(crate) enum HomeItemsEvent {
    Cached(Vec<BaseItemDto>),
    Fresh(anyhow::Result<Vec<BaseItemDto>>),
}

pub(crate) enum ShelfUpdate {
    Render(Vec<BaseItemDto>),
    Clear,
    Keep,
}

pub(crate) fn resolve_shelf_update(
    event: HomeItemsEvent,
    key: &str,
    rendered: &RefCell<HashMap<String, Vec<BaseItemDto>>>,
) -> ShelfUpdate {
    let items = match event {
        HomeItemsEvent::Cached(v) if !v.is_empty() => v,
        HomeItemsEvent::Cached(_) | HomeItemsEvent::Fresh(Err(_)) => return ShelfUpdate::Keep,
        HomeItemsEvent::Fresh(Ok(v)) if v.is_empty() => return ShelfUpdate::Clear,
        HomeItemsEvent::Fresh(Ok(v)) => v,
    };
    if rendered
        .borrow()
        .get(key)
        .is_some_and(|cur| items_content_eq(cur, &items))
    {
        return ShelfUpdate::Keep;
    }
    rendered.borrow_mut().insert(key.to_string(), items.clone());
    ShelfUpdate::Render(items)
}

pub(crate) fn spawn_slot_collection<F, Fut>(
    slot: &TaskSlot,
    api: &Api,
    key: &str,
    fetch: F,
    on_event: impl FnMut(HomeItemsEvent) + 'static,
) where
    F: FnOnce(Api, Session, u64) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<Vec<BaseItemDto>>> + Send + 'static,
{
    let guard = slot.begin(api);
    spawn_collection(
        guard,
        |h| slot.track(h),
        api.clone(),
        key.into(),
        fetch,
        on_event,
    );
}

pub(crate) fn spawn_group_collection<F, Fut>(
    group: &TaskGroupWeak,
    api: &Api,
    key: String,
    fetch: F,
    on_event: impl FnMut(HomeItemsEvent) + 'static,
) where
    F: FnOnce(Api, Session, u64) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<Vec<BaseItemDto>>> + Send + 'static,
{
    if let Some(guard) = group.begin(api) {
        spawn_collection(guard, |h| group.track(h), api.clone(), key, fetch, on_event);
    }
}

fn spawn_collection<F, Fut>(
    guard: TaskGuard,
    track: impl FnOnce(tokio::task::AbortHandle),
    api: Api,
    collection_key: String,
    fetch: F,
    mut on_event: impl FnMut(HomeItemsEvent) + 'static,
) where
    F: FnOnce(Api, Session, u64) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<Vec<BaseItemDto>>> + Send + 'static,
{
    let (session, generation) = (guard.session().clone(), guard.session_generation());
    let (tx, rx) = async_channel::bounded(2);
    let handle = runtime().spawn(async move {
        let scope = CacheScope::from_session(&session);
        if let Some(sc) = scope.clone() {
            let key = collection_key.clone();
            if let Some(snap) = cache::with_store(move |s| s.get_collection(&sc, &key))
                .await
                .flatten()
            {
                let _ = tx.send(HomeItemsEvent::Cached(snap.items)).await;
            }
        }
        let result = fetch(api.clone(), session, generation).await;
        if let (Ok(items), Some(sc)) = (&result, scope) {
            if api.generation() == generation {
                let (items, key) = (items.clone(), collection_key);
                let _ =
                    cache::with_store(move |s| s.save_bundle(&sc, &[], &[(&key, &items)])).await;
            }
        }
        let _ = tx.send(HomeItemsEvent::Fresh(result)).await;
    });
    track(handle.abort_handle());
    glib::spawn_future_local(async move {
        while let Ok(event) = rx.recv().await {
            if !guard.is_current() {
                break;
            }
            on_event(event);
        }
    });
}
