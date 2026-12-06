use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;

use crate::api::Api;
use crate::ui::card;
use crate::ui::runtime;
use crate::ui::{Navigate, Play};

const LANDSCAPE_WIDTH: i32 = 360;
const POSTER_WIDTH: i32 = 180;
pub const CONTINUE_SECTION: &str = "continue-watching";
pub const NEXT_SECTION: &str = "next-up";

pub struct HomeView {
    pub widget: gtk::Box,
    api: Api,
    sections: gtk::Box,
    continue_shelf: Shelf,
    next_shelf: Shelf,
    section_order: Rc<RefCell<Vec<String>>>,
    hidden_sections: Rc<RefCell<Vec<String>>>,
    refresh_generation: Rc<Cell<u64>>,
    navigate: RefCell<Option<Navigate>>,
    play: RefCell<Option<Play>>,
    use_episode_images: Cell<bool>,
}

struct Shelf {
    section: gtk::Box,
    cards: gtk::Box,
    spinner: gtk::Spinner,
}

impl HomeView {
    pub fn new(api: Api) -> Self {
        let sections = gtk::Box::new(gtk::Orientation::Vertical, 24);
        let continue_shelf = make_shelf(&sections, "Continue Watching", false, 215);
        continue_shelf.section.set_widget_name(CONTINUE_SECTION);
        let next_shelf = make_shelf(&sections, "Next Up", true, 215);
        next_shelf.section.set_widget_name(NEXT_SECTION);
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

        HomeView {
            widget: page,
            api,
            sections,
            continue_shelf,
            next_shelf,
            section_order: Rc::new(RefCell::new(Vec::new())),
            hidden_sections: Rc::new(RefCell::new(Vec::new())),
            refresh_generation: Rc::new(Cell::new(0)),
            navigate: RefCell::new(None),
            play: RefCell::new(None),
            use_episode_images: Cell::new(false),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.play.borrow_mut() = Some(cb);
    }

    pub fn set_section_preferences(&self, order: Vec<String>, hidden: Vec<String>) {
        *self.section_order.borrow_mut() = order;
        *self.hidden_sections.borrow_mut() = hidden;
        apply_section_layout(&self.sections, &self.section_order, &self.hidden_sections);
    }

    pub fn set_use_episode_images(&self, enabled: bool) {
        self.use_episode_images.set(enabled);
    }

    fn navigator(&self) -> Option<Navigate> {
        self.navigate.borrow().clone()
    }

    fn player(&self) -> Option<Play> {
        self.play.borrow().clone()
    }

    pub fn clear(&self) {
        self.refresh_generation
            .set(self.refresh_generation.get().wrapping_add(1));
        for shelf in [&self.continue_shelf, &self.next_shelf] {
            for child in crate::ui::children(&shelf.cards) {
                shelf.cards.remove(&child);
            }
            shelf.snapshot().finish_empty();
        }
        for child in crate::ui::children(&self.sections) {
            if child.widget_name().starts_with("latest:") {
                self.sections.remove(&child);
            }
        }
    }

    pub fn refresh(&self) {
        let generation = self.refresh_generation.get().wrapping_add(1);
        self.refresh_generation.set(generation);
        self.continue_shelf.spinner.start();
        self.continue_shelf.spinner.set_visible(true);
        self.next_shelf.spinner.start();
        self.next_shelf.spinner.set_visible(true);
        self.refresh_continue_watching(generation);
        self.refresh_next_up(generation);
        self.refresh_libraries(generation);
    }

    fn refresh_continue_watching(&self, generation: u64) {
        let api_fetch = self.api.clone();
        let api_card = self.api.clone();
        let shelf = self.continue_shelf.snapshot();
        let current_generation = self.refresh_generation.clone();
        let navigate = self.navigator();
        let play = self.player();
        let use_episode_images = self.use_episode_images.get();
        let sections = self.sections.clone();
        let order = self.section_order.clone();
        let hidden = self.hidden_sections.clone();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api_fetch.continue_watching(15).await;
            let _ = tx.send(result).await;
        });
        glib::spawn_future_local(async move {
            let items = match rx.recv().await {
                Ok(Ok(items)) if current_generation.get() == generation => items,
                _ => {
                    if current_generation.get() == generation {
                        shelf.finish_empty();
                    }
                    return;
                }
            };
            if items.is_empty() {
                shelf.finish_empty();
                return;
            }
            shelf.fill(items.iter().map(|item| {
                let (title, subtitle) = continue_texts(item);
                home_card(
                    &api_card,
                    item,
                    &title,
                    &subtitle,
                    true,
                    navigate.clone(),
                    play.clone(),
                    use_episode_images,
                )
            }));
            apply_section_layout(&sections, &order, &hidden);
        });
    }

    fn refresh_next_up(&self, generation: u64) {
        let api_fetch = self.api.clone();
        let api_card = api_fetch.clone();
        let shelf = self.next_shelf.snapshot();
        let current_generation = self.refresh_generation.clone();
        let navigate = self.navigator();
        let play = self.player();
        let use_episode_images = self.use_episode_images.get();
        let sections = self.sections.clone();
        let order = self.section_order.clone();
        let hidden = self.hidden_sections.clone();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api_fetch.next_up(15).await;
            let _ = tx.send(result).await;
        });
        glib::spawn_future_local(async move {
            let items = match rx.recv().await {
                Ok(Ok(items)) if current_generation.get() == generation => items,
                _ => {
                    if current_generation.get() == generation {
                        shelf.finish_empty();
                    }
                    return;
                }
            };
            if items.is_empty() {
                shelf.finish_empty();
                return;
            }
            shelf.fill(items.iter().map(|item| {
                let title = item
                    .series_name
                    .clone()
                    .unwrap_or_else(|| item.name.clone().unwrap_or_default());
                let subtitle = format!(
                    "{} - {}",
                    card::episode_label(item),
                    item.name.as_deref().unwrap_or("Episode")
                );
                home_card(
                    &api_card,
                    item,
                    &title,
                    &subtitle,
                    false,
                    navigate.clone(),
                    play.clone(),
                    use_episode_images,
                )
            }));
            apply_section_layout(&sections, &order, &hidden);
        });
    }

    fn refresh_libraries(&self, generation: u64) {
        let api_fetch = self.api.clone();
        let api_request = api_fetch.clone();
        let sections = self.sections.clone();
        let order = self.section_order.clone();
        let hidden = self.hidden_sections.clone();
        let current_generation = self.refresh_generation.clone();
        let navigate = self.navigator();
        let play = self.player();
        for child in crate::ui::children(&sections) {
            if child.widget_name().starts_with("latest:") {
                sections.remove(&child);
            }
        }
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api_request.views().await;
            let _ = tx.send(result).await;
        });
        glib::spawn_future_local(async move {
            let views = match rx.recv().await {
                Ok(Ok(views)) if current_generation.get() == generation => views,
                _ => return,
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
                    &api_fetch,
                    &sections,
                    &view_id,
                    &format!("Latest {name}"),
                    view.collection_type.as_deref(),
                    generation,
                    current_generation.clone(),
                    navigate.clone(),
                    play.clone(),
                    order.clone(),
                    hidden.clone(),
                );
            }
        });
    }
}

#[derive(Clone)]
struct ShelfHandles {
    section: gtk::Box,
    cards: gtk::Box,
    spinner: gtk::Spinner,
}

impl Shelf {
    fn snapshot(&self) -> ShelfHandles {
        ShelfHandles {
            section: self.section.clone(),
            cards: self.cards.clone(),
            spinner: self.spinner.clone(),
        }
    }
}

impl ShelfHandles {
    fn fill(&self, cards: impl Iterator<Item = gtk::Box>) {
        for child in crate::ui::children(&self.cards) {
            self.cards.remove(&child);
        }
        for card in cards {
            self.cards.append(&card);
        }
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.section.set_visible(true);
    }

    fn finish_empty(&self) {
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.section.set_visible(false);
    }
}

fn make_shelf(parent: &gtk::Box, title: &str, with_arrows: bool, min_height: i32) -> Shelf {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 8);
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
        let scroller_clone = scroller.clone();
        previous.connect_clicked(move |_| scroll_step(&scroller_clone, false));
        let scroller_clone = scroller.clone();
        next.connect_clicked(move |_| scroll_step(&scroller_clone, true));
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

fn home_card(
    api: &Api,
    item: &crate::api::models::BaseItemDto,
    title: &str,
    subtitle: &str,
    show_progress: bool,
    navigate: Option<Navigate>,
    play: Option<Play>,
    use_episode_images: bool,
) -> gtk::Box {
    card::build_landscape_with_episode_images(
        api,
        item,
        title,
        subtitle,
        LANDSCAPE_WIDTH,
        show_progress,
        navigate,
        play,
        use_episode_images,
    )
}

fn continue_texts(item: &crate::api::models::BaseItemDto) -> (String, String) {
    if item.item_type() == "Episode" {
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
    } else {
        (item.name.clone().unwrap_or_default(), year_text(item))
    }
}

fn year_text(item: &crate::api::models::BaseItemDto) -> String {
    item.production_year
        .map(|year| year.to_string())
        .unwrap_or_default()
}

fn library_shelf(
    api: &Api,
    shelves: &gtk::Box,
    library_id: &str,
    shelf_title: &str,
    collection_type: Option<&str>,
    generation: u64,
    current_generation: Rc<Cell<u64>>,
    navigate: Option<Navigate>,
    play: Option<Play>,
    order: Rc<RefCell<Vec<String>>>,
    hidden: Rc<RefCell<Vec<String>>>,
) {
    let shelf = make_shelf(shelves, shelf_title, true, 310);
    shelf
        .section
        .set_widget_name(&format!("latest:{library_id}"));
    let handles = shelf.snapshot();
    handles.spinner.start();
    handles.spinner.set_visible(true);

    let api = api.clone();
    let api_card = api.clone();
    let library_id = library_id.to_string();
    let item_types = library_item_types(collection_type);
    let sections = shelves.clone();
    let (tx, rx) = bounded(1);
    runtime().spawn(async move {
        let result = api
            .items(
                Some(&library_id),
                item_types,
                true,
                Some("DateCreated"),
                Some("Descending"),
                None,
                None,
                Some(15),
            )
            .await;
        let _ = tx.send(result).await;
    });
    glib::spawn_future_local(async move {
        let items = match rx.recv().await {
            Ok(Ok(items)) if current_generation.get() == generation => items,
            _ => {
                if current_generation.get() == generation {
                    handles.finish_empty();
                    apply_section_layout(&sections, &order, &hidden);
                }
                return;
            }
        };
        if items.is_empty() {
            handles.finish_empty();
            apply_section_layout(&sections, &order, &hidden);
            return;
        }
        handles.fill(items.iter().map(|item| {
            let tile = card::build(
                &api_card,
                item,
                POSTER_WIDTH,
                false,
                navigate.clone(),
                play.clone(),
            );
            tile
        }));
        apply_section_layout(&sections, &order, &hidden);
    });
}

fn apply_section_layout(
    sections: &gtk::Box,
    order: &Rc<RefCell<Vec<String>>>,
    hidden: &Rc<RefCell<Vec<String>>>,
) {
    let children = crate::ui::children(sections);
    let mut remaining = children.clone();
    let mut ordered = Vec::with_capacity(children.len());
    for id in order.borrow().iter() {
        if let Some(index) = remaining
            .iter()
            .position(|child| child.widget_name() == id.as_str())
        {
            ordered.push(remaining.remove(index));
        }
    }
    ordered.extend(remaining);
    for child in &children {
        sections.remove(child);
    }
    let hidden = hidden.borrow();
    for child in ordered {
        let is_hidden = hidden.iter().any(|id| id == child.widget_name().as_str());
        child.set_visible(!is_hidden && section_has_cards(&child));
        sections.append(&child);
    }
}

fn section_has_cards(section: &gtk::Widget) -> bool {
    let Some(scroller) = section.last_child() else {
        return false;
    };
    let Ok(scroller) = scroller.downcast::<gtk::ScrolledWindow>() else {
        return false;
    };
    let Some(cards) = scroller.child() else {
        return false;
    };
    cards.observe_children().n_items() > 0
}

/// Latest shelves cover only movies and shows; collections and other video
/// libraries are reachable through the topbar instead.
fn is_movie_or_show_library(view: &crate::api::models::BaseItemDto) -> bool {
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
