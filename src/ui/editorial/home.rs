use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::gtk;
use adw::gtk::prelude::*;

use super::media_page::{HeroTitle, MediaPage};
use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::card::{self, CardAspect, CardImageSource, CardOptions};
use crate::ui::task::{TaskGroup, TaskGroupWeak, TaskSlot};
use crate::ui::{set_play_button_content, Navigate, Play};

const LANDSCAPE_WIDTH: i32 = 340;
const POSTER_WIDTH: i32 = 176;
pub const CONTINUE_SECTION: &str = "continue-watching";
pub const NEXT_SECTION: &str = "next-up";

pub struct HomeView {
    pub widget: gtk::Box,
    api: Api,
    layout: HomeLayoutState,
    spotlight: HeroSpotlight,
    continue_shelf: Shelf,
    next_shelf: Shelf,
    continue_slot: TaskSlot,
    next_slot: TaskSlot,
    libraries_slot: TaskSlot,
    shelf_tasks: TaskGroup,
}

#[derive(Clone)]
struct HeroSpotlight {
    page: MediaPage,
    container: gtk::Box,
    kicker: gtk::Label,
    title: HeroTitle,
    subtitle: gtk::Label,
    play_button: gtk::Button,
    priority: Rc<Cell<u8>>,
    target: Rc<RefCell<Option<(BaseItemDto, String)>>>,
}

impl HeroSpotlight {
    fn new(
        page: MediaPage,
        container: gtk::Box,
        kicker: gtk::Label,
        title: HeroTitle,
        subtitle: gtk::Label,
        play_button: gtk::Button,
    ) -> Self {
        Self {
            page,
            container,
            kicker,
            title,
            subtitle,
            play_button,
            priority: Rc::new(Cell::new(u8::MAX)),
            target: Rc::new(RefCell::new(None)),
        }
    }

    fn reset(&self) {
        self.priority.set(u8::MAX);
        *self.target.borrow_mut() = None;
        self.container.set_visible(false);
        self.title.clear_logo();
        self.page.clear_backdrop();
    }

    /// Update the spotlight if `candidate_priority` is higher (lower number)
    /// than what is currently featured (0 = Continue Watching, 1 = Next Up,
    /// 2 = Recently Added).
    fn propose(&self, api: &Api, priority: u8, kicker: &str, item: &BaseItemDto) {
        if priority > self.priority.get() {
            return;
        }
        let Some(id) = item.id.as_deref().filter(|id| !id.is_empty()) else {
            return;
        };
        let _ = id;
        self.priority.set(priority);

        let item_type = item.item_type().to_string();
        let display_name = if item_type == "Episode" {
            item.series_name
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| item.name.clone())
                .unwrap_or_default()
        } else {
            item.name.clone().unwrap_or_default()
        };

        let subtitle = if item_type == "Episode" {
            let ep_code = card::episode_label(item);
            let ep_name = item.name.as_deref().unwrap_or("");
            match (ep_code.is_empty(), ep_name.is_empty()) {
                (false, false) => format!("{ep_code}  ·  {ep_name}"),
                (false, true) => ep_code,
                (true, false) => ep_name.to_string(),
                (true, true) => String::new(),
            }
        } else {
            let mut parts = Vec::new();
            if let Some(year) = item.production_year {
                parts.push(year.to_string());
            }
            if let Some(rating) = item.community_rating {
                parts.push(format!("★ {rating:.1}"));
            }
            if let Some(genres) = &item.genres {
                let joined: Vec<&str> = genres
                    .iter()
                    .map(String::as_str)
                    .filter(|g| !g.is_empty())
                    .take(2)
                    .collect();
                if !joined.is_empty() {
                    parts.push(joined.join(", "));
                }
            }
            parts.join("  ·  ")
        };

        let resume_label = item
            .user_data
            .as_ref()
            .and_then(|u| u.playback_position_ticks)
            .filter(|t| *t > 0)
            .filter(|_| {
                !item
                    .user_data
                    .as_ref()
                    .and_then(|u| u.played)
                    .unwrap_or(false)
            })
            .map(|ticks| {
                format!(
                    "Resume · {}",
                    card::format_playback_seconds(ticks as f64 / 10_000_000.0)
                )
            });

        self.kicker.set_text(kicker);
        self.title.set_text(&display_name);
        self.title.load_logo_for_item(api, item);
        self.subtitle.set_text(&subtitle);
        self.subtitle.set_visible(!subtitle.is_empty());
        set_play_button_content(&self.play_button, resume_label.as_deref().unwrap_or("Play"));

        let nav_name = item.name.clone().unwrap_or_else(|| display_name.clone());
        *self.target.borrow_mut() = Some((item.clone(), nav_name));
        self.page.set_backdrop_for_item(api, item);
        self.container.set_visible(true);
    }
}

#[derive(Clone)]
struct HomeLayoutState {
    sections: gtk::Box,
    order: Rc<RefCell<Vec<String>>>,
    hidden: Rc<RefCell<Vec<String>>>,
    has_cards: Rc<RefCell<HashMap<String, bool>>>,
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

    fn remove_latest(&self) {
        let mut has_cards = self.has_cards.borrow_mut();
        for child in crate::ui::children(&self.sections) {
            let name = child.widget_name();
            if name.starts_with("latest:") {
                has_cards.remove(name.as_str());
                self.sections.remove(&child);
            }
        }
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
        crate::ui::style::ensure_registered();

        // Editorial full-bleed hero spotlight (Continue Watching / Next Up / Featured)
        let kicker = gtk::Label::new(Some("CONTINUE WATCHING"));
        kicker.set_xalign(0.0);
        kicker.add_css_class("editorial-kicker");

        let hero_title = HeroTitle::new();

        let subtitle = gtk::Label::new(None);
        subtitle.set_xalign(0.0);
        subtitle.set_wrap(true);
        subtitle.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        subtitle.add_css_class("editorial-subtitle");
        subtitle.set_visible(false);

        let play_button = gtk::Button::new();
        set_play_button_content(&play_button, "Play");
        play_button.add_css_class("editorial-play-pill");
        play_button.set_halign(gtk::Align::Start);
        play_button.set_valign(gtk::Align::Center);
        play_button.set_cursor_from_name(Some("pointer"));

        let info_button = gtk::Button::from_icon_name("dialog-information-symbolic");
        info_button.add_css_class("editorial-glass-icon");
        info_button.set_halign(gtk::Align::Start);
        info_button.set_valign(gtk::Align::Center);
        info_button.set_tooltip_text(Some("View details"));
        info_button.set_cursor_from_name(Some("pointer"));

        let hero_actions = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        hero_actions.set_margin_top(10);
        hero_actions.append(&play_button);
        hero_actions.append(&info_button);

        let hero = gtk::Box::new(gtk::Orientation::Vertical, 10);
        hero.set_halign(gtk::Align::Start);
        hero.append(&kicker);
        hero.append(&hero_title.widget);
        hero.append(&subtitle);
        hero.append(&hero_actions);
        hero.set_visible(false);

        let sections = gtk::Box::new(gtk::Orientation::Vertical, 28);
        sections.set_margin_top(12);
        let continue_shelf =
            make_shelf(&sections, CONTINUE_SECTION, "Continue Watching", true, 224);
        let next_shelf = make_shelf(&sections, NEXT_SECTION, "Next Up", true, 224);
        sections.set_vexpand(false);

        let page = MediaPage::new_showcase(&hero, &sections);
        hero_title.bind_responsive(&page);

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.set_vexpand(true);
        outer.append(&page.widget);

        let layout = HomeLayoutState {
            sections,
            order: Rc::new(RefCell::new(Vec::new())),
            hidden: Rc::new(RefCell::new(Vec::new())),
            has_cards: Rc::new(RefCell::new(HashMap::new())),
            navigate: Rc::new(RefCell::new(None)),
            play: Rc::new(RefCell::new(None)),
            use_episode_images: Rc::new(Cell::new(false)),
        };

        let spotlight = HeroSpotlight::new(
            page,
            hero,
            kicker,
            hero_title,
            subtitle,
            play_button.clone(),
        );

        {
            let target = spotlight.target.clone();
            let play = layout.play.clone();
            play_button.connect_clicked(move |_| {
                let t = target.borrow().clone();
                let cb = play.borrow().clone();
                if let (Some((item, _)), Some(cb)) = (t, cb) {
                    cb(item);
                }
            });
        }
        {
            let target = spotlight.target.clone();
            let nav = layout.navigate.clone();
            info_button.connect_clicked(move |_| {
                let t = target.borrow().clone();
                let cb = nav.borrow().clone();
                if let (Some((item, nav_name)), Some(cb)) = (t, cb) {
                    let id = item.id.clone().unwrap_or_default();
                    let kind = item.item_type().to_string();
                    cb(id, nav_name, kind);
                }
            });
        }

        HomeView {
            widget: outer,
            api,
            layout,
            spotlight,
            continue_shelf,
            next_shelf,
            continue_slot: TaskSlot::new(),
            next_slot: TaskSlot::new(),
            libraries_slot: TaskSlot::new(),
            shelf_tasks: TaskGroup::new(),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.layout.navigate.borrow_mut() = Some(cb);
    }

    pub fn page(&self) -> &MediaPage {
        &self.spotlight.page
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
    }

    pub fn clear(&self) {
        self.continue_slot.cancel();
        self.next_slot.cancel();
        self.libraries_slot.cancel();
        self.shelf_tasks.clear();
        self.spotlight.reset();
        for shelf in [&self.continue_shelf, &self.next_shelf] {
            shelf.handles(&self.layout).finish_empty();
        }
        self.layout.remove_latest();
    }

    pub fn refresh(&self) {
        self.shelf_tasks.clear();
        self.layout.remove_latest();
        self.spotlight.priority.set(u8::MAX);
        self.refresh_continue_watching();
        self.refresh_next_up();
        self.refresh_libraries();
    }

    fn refresh_continue_watching(&self) {
        let handles = self.continue_shelf.handles(&self.layout);
        handles.start_loading();
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        let spotlight = self.spotlight.clone();
        self.continue_slot.spawn_with(
            &self.api,
            |api, _, _| async move { api.continue_watching(15).await },
            move |_, result| {
                if let Ok(items) = &result {
                    if let Some(first) = items.first() {
                        spotlight.propose(&api_card, 0, "CONTINUE WATCHING", first);
                    }
                }
                populate_landscape_shelf(&handles, &api_card, &layout, result, true);
            },
        );
    }

    fn refresh_next_up(&self) {
        let handles = self.next_shelf.handles(&self.layout);
        handles.start_loading();
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        let spotlight = self.spotlight.clone();
        self.next_slot.spawn_with(
            &self.api,
            |api, _, _| async move { api.next_up(15).await },
            move |_, result| {
                if let Ok(items) = &result {
                    if let Some(first) = items.first() {
                        spotlight.propose(&api_card, 1, "NEXT UP", first);
                    }
                }
                populate_landscape_shelf(&handles, &api_card, &layout, result, false);
            },
        );
    }

    fn refresh_libraries(&self) {
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        let spotlight = self.spotlight.clone();
        let shelf_tasks = self.shelf_tasks.downgrade();
        self.libraries_slot.spawn_with(
            &self.api,
            |api, _, _| async move { api.views().await },
            move |_, result| {
                let Ok(views) = result else {
                    return;
                };
                for view in views {
                    if !is_movie_or_show_library(&view) {
                        continue;
                    }
                    let name = view.name.clone().unwrap_or_default();
                    let view_id = view.id.clone().unwrap_or_default();
                    if view_id.is_empty() {
                        continue;
                    }
                    library_shelf(
                        &api_card,
                        &layout,
                        &spotlight,
                        &shelf_tasks,
                        &view_id,
                        &format!("Latest {name}"),
                        view.collection_type.as_deref(),
                    );
                }
            },
        );
    }
}

fn populate_landscape_shelf(
    handles: &ShelfHandles,
    api: &Api,
    layout: &HomeLayoutState,
    result: anyhow::Result<Vec<BaseItemDto>>,
    is_continue: bool,
) {
    let Ok(items) = result else {
        handles.finish_empty();
        layout.apply();
        return;
    };
    if items.is_empty() {
        handles.finish_empty();
        layout.apply();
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
    layout.apply();
}

fn library_shelf(
    api: &Api,
    layout: &HomeLayoutState,
    spotlight: &HeroSpotlight,
    shelf_tasks: &TaskGroupWeak,
    library_id: &str,
    shelf_title: &str,
    collection_type: Option<&str>,
) {
    let key = format!("latest:{library_id}");
    let shelf = make_shelf(&layout.sections, &key, shelf_title, true, 326);
    let handles = shelf.handles(layout);
    handles.start_loading();

    let api_card = api.clone();
    let layout = layout.clone();
    let spotlight = spotlight.clone();
    let library_id = library_id.to_string();
    let item_types = library_item_types(collection_type);
    shelf_tasks.spawn_with(
        api,
        move |api, _, _| async move {
            api.items(
                Some(&library_id),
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
        move |_, result| {
            let Ok(items) = result else {
                handles.finish_empty();
                layout.apply();
                return;
            };
            if items.is_empty() {
                handles.finish_empty();
                layout.apply();
                return;
            }
            if let Some(first) = items.first() {
                spotlight.propose(&api_card, 2, "RECENTLY ADDED", first);
            }
            let navigate = layout.navigate.borrow().clone();
            let play = layout.play.borrow().clone();
            handles.fill(items.iter().map(|item| {
                card::build(
                    &api_card,
                    item,
                    POSTER_WIDTH,
                    false,
                    navigate.clone(),
                    play.clone(),
                )
            }));
            layout.apply();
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
    let section = gtk::Box::new(gtk::Orientation::Vertical, 12);
    section.set_widget_name(key);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let label = gtk::Label::new(Some(title));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.add_css_class("shelf-heading");
    header.append(&label);
    let spinner = gtk::Spinner::new();
    spinner.set_valign(gtk::Align::Center);
    header.append(&spinner);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    scroller.set_propagate_natural_height(true);
    scroller.set_hexpand(true);
    scroller.set_min_content_height(min_height);
    let cards = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    cards.set_margin_top(4);
    cards.set_margin_bottom(14);
    scroller.set_child(Some(&cards));

    if with_arrows {
        let previous = gtk::Button::from_icon_name("go-previous-symbolic");
        previous.add_css_class("circular");
        previous.add_css_class("flat");
        previous.add_css_class("shelf-nav-btn");
        previous.set_tooltip_text(Some("Scroll left"));
        previous.set_valign(gtk::Align::Center);
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        next.add_css_class("circular");
        next.add_css_class("flat");
        next.add_css_class("shelf-nav-btn");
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
        "{} · {}",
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

/// Latest shelves cover only movies and shows; collections and other video
/// libraries are reachable through the topbar instead.
fn is_movie_or_show_library(view: &BaseItemDto) -> bool {
    matches!(
        view.collection_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "movies" | "tvshows"
    )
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
