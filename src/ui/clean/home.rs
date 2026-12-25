use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::models::BaseItemDto;
use crate::api::{Api, Session};
use crate::ui::card::{self, CardAspect, CardImageSource, CardOptions};
use crate::ui::home::{HomeCache, ShelfAction};
use crate::ui::task::{TaskGroup, TaskGroupWeak, TaskSlot};
use crate::ui::{Navigate, Play};

const LANDSCAPE_WIDTH: i32 = 360;
const POSTER_WIDTH: i32 = 180;
pub const CONTINUE_SECTION: &str = "continue-watching";
pub const NEXT_SECTION: &str = "next-up";

pub struct HomeView {
    pub widget: gtk::Box,
    api: Api,
    layout: HomeLayoutState,
    continue_shelf: Shelf,
    next_shelf: Shelf,
    continue_slot: TaskSlot,
    next_slot: TaskSlot,
    shelf_tasks: TaskGroup,
}

#[derive(Clone)]
struct HomeLayoutState {
    sections: gtk::Box,
    order: Rc<RefCell<Vec<String>>>,
    hidden: Rc<RefCell<Vec<String>>>,
    has_cards: Rc<RefCell<HashMap<String, bool>>>,
    latest_shelves: Rc<RefCell<HashMap<String, Shelf>>>,
    cache: Rc<RefCell<HomeCache>>,
    navigate: Rc<RefCell<Option<Navigate>>>,
    play: Rc<RefCell<Option<Play>>>,
    use_episode_images: Rc<Cell<bool>>,
}

impl HomeLayoutState {
    fn apply(&self) {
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

    fn set_populated(&self, key: &str, populated: bool) {
        self.has_cards
            .borrow_mut()
            .insert(key.to_string(), populated);
    }

    fn ensure_latest_shelf(&self, library_id: &str, shelf_title: &str) -> ShelfHandles {
        let mut shelves = self.latest_shelves.borrow_mut();
        shelves
            .entry(library_id.to_string())
            .or_insert_with(|| {
                make_shelf(
                    &self.sections,
                    &format!("latest:{library_id}"),
                    shelf_title,
                    true,
                    310,
                )
            })
            .handles(self)
    }

    fn retain_latest(&self, keep: &HashSet<String>) {
        let mut shelves = self.latest_shelves.borrow_mut();
        let mut has_cards = self.has_cards.borrow_mut();
        shelves.retain(|id, shelf| {
            let kept = keep.contains(id);
            if !kept {
                has_cards.remove(&shelf.key);
                self.sections.remove(&shelf.section);
            }
            kept
        });
    }
}

struct Shelf {
    section: gtk::Box,
    cards: gtk::Box,
    spinner: gtk::Spinner,
    key: String,
}

#[derive(Clone)]
struct ShelfHandles {
    section: gtk::Box,
    cards: gtk::Box,
    spinner: gtk::Spinner,
    key: String,
    layout: HomeLayoutState,
}

impl Shelf {
    fn handles(&self, layout: &HomeLayoutState) -> ShelfHandles {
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
    fn start_loading(&self) {
        self.spinner.start();
        self.spinner.set_visible(true);
    }

    fn finish(&self, action: ShelfAction, render: impl FnOnce(&[BaseItemDto])) {
        match action {
            ShelfAction::Keep => {
                self.spinner.stop();
                self.spinner.set_visible(false);
            }
            ShelfAction::Empty => {
                self.finish_empty();
                self.layout.apply();
            }
            ShelfAction::Render(items) => {
                render(&items);
                self.layout.apply();
            }
        }
    }

    fn fill(&self, cards: impl Iterator<Item = gtk::Box>) {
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

    fn finish_empty(&self) {
        for child in crate::ui::children(&self.cards) {
            self.cards.remove(&child);
        }
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.layout.set_populated(&self.key, false);
        self.section.set_visible(false);
    }
}

impl HomeView {
    pub fn new(api: Api) -> Self {
        let sections = gtk::Box::new(gtk::Orientation::Vertical, 24);
        let continue_shelf =
            make_shelf(&sections, CONTINUE_SECTION, "Continue Watching", false, 215);
        let next_shelf = make_shelf(&sections, NEXT_SECTION, "Next Up", true, 215);
        sections.set_vexpand(false);

        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        let wrapper = gtk::Box::new(gtk::Orientation::Vertical, 0);
        wrapper.set_margin_top(20);
        wrapper.set_margin_bottom(20);
        wrapper.set_margin_start(24);
        wrapper.set_margin_end(24);
        wrapper.set_vexpand(true);
        wrapper.append(&sections);
        scroller.set_child(Some(&wrapper));

        let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        page.set_vexpand(true);
        page.append(&scroller);

        let layout = HomeLayoutState {
            sections,
            order: Rc::new(RefCell::new(Vec::new())),
            hidden: Rc::new(RefCell::new(Vec::new())),
            has_cards: Rc::new(RefCell::new(HashMap::new())),
            latest_shelves: Rc::new(RefCell::new(HashMap::new())),
            cache: Rc::new(RefCell::new(HomeCache::default())),
            navigate: Rc::new(RefCell::new(None)),
            play: Rc::new(RefCell::new(None)),
            use_episode_images: Rc::new(Cell::new(false)),
        };

        HomeView {
            widget: page,
            api,
            layout,
            continue_shelf,
            next_shelf,
            continue_slot: TaskSlot::new(),
            next_slot: TaskSlot::new(),
            shelf_tasks: TaskGroup::new(),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.layout.navigate.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.layout.play.borrow_mut() = Some(cb);
    }

    pub fn set_section_preferences(&self, order: Vec<String>, hidden: Vec<String>) {
        *self.layout.order.borrow_mut() = order;
        *self.layout.hidden.borrow_mut() = hidden;
        self.layout.apply();
    }

    pub fn set_use_episode_images(&self, enabled: bool) {
        self.layout.use_episode_images.set(enabled);
        let mut cache = self.layout.cache.borrow_mut();
        cache.continue_watching.clear();
        cache.next_up.clear();
    }

    pub fn clear(&self) {
        self.continue_slot.cancel();
        self.next_slot.cancel();
        self.shelf_tasks.clear();
        *self.layout.cache.borrow_mut() = HomeCache::default();
        for shelf in [&self.continue_shelf, &self.next_shelf] {
            shelf.handles(&self.layout).finish_empty();
        }
        self.layout.retain_latest(&HashSet::new());
    }

    pub(crate) fn hydrate_from_cache(&self, cached: HomeCache) {
        render_landscape(
            &self.continue_shelf.handles(&self.layout),
            &self.api,
            &self.layout,
            &cached.continue_watching,
            true,
        );
        render_landscape(
            &self.next_shelf.handles(&self.layout),
            &self.api,
            &self.layout,
            &cached.next_up,
            false,
        );
        let keep: HashSet<String> = cached.latest.iter().map(|s| s.library_id.clone()).collect();
        self.layout.retain_latest(&keep);
        for entry in &cached.latest {
            let handles = self
                .layout
                .ensure_latest_shelf(&entry.library_id, &entry.title);
            render_latest(&handles, &self.api, &self.layout, &entry.items);
        }
        *self.layout.cache.borrow_mut() = cached;
        self.layout.apply();
    }

    pub fn refresh_with_views(&self, views: Option<Vec<BaseItemDto>>) {
        self.refresh_user_data_shelves();
        if let Some(views) = views {
            self.refresh_latest_shelves(views);
        }
    }

    pub fn refresh_user_data_shelves(&self) {
        self.refresh_continue_watching();
        self.refresh_next_up();
    }

    pub fn refresh_latest_shelves(&self, views: Vec<BaseItemDto>) {
        self.shelf_tasks.clear();
        let (keep, specs) = self.layout.cache.borrow_mut().prepare_latest_views(views);
        self.layout.retain_latest(&keep);
        let shelf_tasks = self.shelf_tasks.downgrade();
        for (id, name, col_type) in specs {
            library_shelf(
                &self.api,
                &self.layout,
                &shelf_tasks,
                &id,
                &format!("Latest {name}"),
                col_type.as_deref(),
            );
        }
        self.layout.apply();
    }

    fn refresh_continue_watching(&self) {
        let handles = self.continue_shelf.handles(&self.layout);
        if !self.layout.cache.borrow().has_landscape(true) {
            handles.start_loading();
        }
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        self.continue_slot.spawn_with(
            &self.api,
            |api, _, _| async move { api.continue_watching(15).await },
            move |guard, result| {
                populate_landscape_shelf(
                    &handles,
                    &api_card,
                    &layout,
                    guard.session(),
                    result,
                    true,
                );
            },
        );
    }

    fn refresh_next_up(&self) {
        let handles = self.next_shelf.handles(&self.layout);
        if !self.layout.cache.borrow().has_landscape(false) {
            handles.start_loading();
        }
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        self.next_slot.spawn_with(
            &self.api,
            |api, _, _| async move { api.next_up(15).await },
            move |guard, result| {
                populate_landscape_shelf(
                    &handles,
                    &api_card,
                    &layout,
                    guard.session(),
                    result,
                    false,
                );
            },
        );
    }
}

fn populate_landscape_shelf(
    handles: &ShelfHandles,
    api: &Api,
    layout: &HomeLayoutState,
    session: &Session,
    result: anyhow::Result<Vec<BaseItemDto>>,
    is_continue: bool,
) {
    let action = layout
        .cache
        .borrow_mut()
        .handle_landscape(is_continue, result, session);
    handles.finish(action, |items| {
        render_landscape(handles, api, layout, items, is_continue)
    });
}

fn render_landscape(
    handles: &ShelfHandles,
    api: &Api,
    layout: &HomeLayoutState,
    items: &[BaseItemDto],
    is_continue: bool,
) {
    if items.is_empty() {
        handles.finish_empty();
        return;
    }
    let navigate = layout.navigate.borrow().clone();
    let play = layout.play.borrow().clone();
    let use_episode_images = layout.use_episode_images.get();
    handles.fill(items.iter().map(|item| {
        let (title, subtitle) = if is_continue {
            continue_texts(item)
        } else {
            next_up_texts(item)
        };
        card::build_card(CardOptions {
            api,
            item,
            aspect: CardAspect::Landscape,
            width: LANDSCAPE_WIDTH,
            title: &title,
            subtitle: &subtitle,
            show_progress: is_continue,
            navigate: navigate.clone(),
            play: play.clone(),
            image_source: CardImageSource::Landscape { use_episode_images },
        })
        .widget
    }));
}

fn render_latest(
    handles: &ShelfHandles,
    api: &Api,
    layout: &HomeLayoutState,
    items: &[BaseItemDto],
) {
    if items.is_empty() {
        handles.finish_empty();
        return;
    }
    let navigate = layout.navigate.borrow().clone();
    let play = layout.play.borrow().clone();
    handles.fill(items.iter().map(|item| {
        card::build(
            api,
            item,
            POSTER_WIDTH,
            false,
            navigate.clone(),
            play.clone(),
        )
    }));
}

fn library_shelf(
    api: &Api,
    layout: &HomeLayoutState,
    shelf_tasks: &TaskGroupWeak,
    library_id: &str,
    shelf_title: &str,
    collection_type: Option<&str>,
) {
    let handles = layout.ensure_latest_shelf(library_id, shelf_title);
    if !layout.cache.borrow().has_latest(library_id) {
        handles.start_loading();
    }

    let api_card = api.clone();
    let layout = layout.clone();
    let lib_id = library_id.to_string();
    let fetch_id = lib_id.clone();
    let title = shelf_title.to_string();
    let item_types = library_item_types(collection_type);
    shelf_tasks.spawn_with(
        api,
        move |api, _, _| async move {
            api.items(
                Some(&fetch_id),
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
        move |guard, result| {
            let action =
                layout
                    .cache
                    .borrow_mut()
                    .handle_latest(&lib_id, title, result, guard.session());
            handles.finish(action, |items| {
                render_latest(&handles, &api_card, &layout, items)
            });
        },
    );
}

fn make_shelf(
    parent: &gtk::Box,
    key: &str,
    title: &str,
    with_arrows: bool,
    min_height: i32,
) -> Shelf {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 8);
    section.set_widget_name(key);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let label = gtk::Label::new(Some(title));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.add_css_class("title-2");
    label.add_css_class("heading");
    header.append(&label);
    let spinner = gtk::Spinner::new();
    spinner.set_valign(gtk::Align::Center);
    header.append(&spinner);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    scroller.set_hexpand(true);
    scroller.set_min_content_height(min_height);
    let cards = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    cards.set_margin_bottom(20);
    scroller.set_child(Some(&cards));

    if with_arrows {
        let previous = gtk::Button::from_icon_name("go-previous-symbolic");
        previous.add_css_class("circular");
        previous.add_css_class("flat");
        previous.set_tooltip_text(Some("Scroll left"));
        previous.set_valign(gtk::Align::Center);
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        next.add_css_class("circular");
        next.add_css_class("flat");
        next.set_tooltip_text(Some("Scroll right"));
        next.set_valign(gtk::Align::Center);
        let scroller_weak = scroller.downgrade();
        previous.connect_clicked(move |_| {
            if let Some(scroller) = scroller_weak.upgrade() {
                scroll_step(&scroller, false);
            }
        });
        let scroller_weak = scroller.downgrade();
        next.connect_clicked(move |_| {
            if let Some(scroller) = scroller_weak.upgrade() {
                scroll_step(&scroller, true);
            }
        });
        header.append(&previous);
        header.append(&next);
    }

    section.append(&header);
    section.append(&scroller);
    parent.append(&section);
    Shelf {
        section,
        cards,
        spinner,
        key: key.to_string(),
    }
}

fn scroll_step(scroller: &gtk::ScrolledWindow, forward: bool) {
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

fn next_up_texts(item: &BaseItemDto) -> (String, String) {
    let title = item
        .series_name
        .clone()
        .unwrap_or_else(|| item.name.clone().unwrap_or_default());
    let subtitle = format!(
        "{} - {}",
        card::episode_label(item),
        item.name.as_deref().unwrap_or("Episode")
    );
    (title, subtitle)
}

fn continue_texts(item: &BaseItemDto) -> (String, String) {
    if item.item_type() == "Episode" {
        next_up_texts(item)
    } else {
        (item.name.clone().unwrap_or_default(), year_text(item))
    }
}

fn year_text(item: &BaseItemDto) -> String {
    item.production_year
        .map(|year| year.to_string())
        .unwrap_or_default()
}

fn library_item_types(collection_type: Option<&str>) -> &'static [&'static str] {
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
