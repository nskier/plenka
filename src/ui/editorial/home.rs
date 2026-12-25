use std::cell::RefCell;
use std::rc::Rc;

use adw::gtk;
use adw::gtk::prelude::*;

use super::media_page::{HeroTitle, MediaPage};
use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::card;
use crate::ui::home::{
    populate_landscape_shelf, refresh_latest_shelves, scroll_step, spawn_slot_collection,
    HomeItemsEvent, HomeLayoutState, Shelf, CONTINUE_SECTION, NEXT_SECTION,
};
use crate::ui::task::{TaskGroup, TaskSlot};
use crate::ui::{set_play_button_content, Navigate, Play};

const LANDSCAPE_WIDTH: i32 = 340;
const POSTER_WIDTH: i32 = 176;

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

type SpotlightEntry = Option<(String, BaseItemDto)>;

#[derive(Clone)]
struct HeroSpotlight {
    page: MediaPage,
    container: gtk::Box,
    kicker: gtk::Label,
    title: HeroTitle,
    subtitle: gtk::Label,
    play_button: gtk::Button,
    slots: Rc<RefCell<[SpotlightEntry; 3]>>,
    rendered: Rc<RefCell<SpotlightEntry>>,
    target: Rc<RefCell<Option<(String, String, String)>>>,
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
            slots: Rc::new(RefCell::new([None, None, None])),
            rendered: Rc::new(RefCell::new(None)),
            target: Rc::new(RefCell::new(None)),
        }
    }

    fn reset(&self) {
        *self.slots.borrow_mut() = [None, None, None];
        *self.rendered.borrow_mut() = None;
        *self.target.borrow_mut() = None;
        self.container.set_visible(false);
        self.title.clear_logo();
        self.page.clear_backdrop();
    }

    fn set_slot(&self, api: &Api, priority: usize, kicker: &str, item: Option<&BaseItemDto>) {
        if priority >= 3 {
            return;
        }
        {
            let mut slots = self.slots.borrow_mut();
            slots[priority] = item
                .filter(|i| i.id.as_deref().is_some_and(|id| !id.is_empty()))
                .map(|i| (kicker.to_string(), i.clone()));
        }
        let chosen = self.slots.borrow().iter().find_map(|slot| slot.clone());
        match chosen {
            None => {
                if self.rendered.borrow_mut().take().is_some() {
                    *self.target.borrow_mut() = None;
                    self.container.set_visible(false);
                    self.title.clear_logo();
                    self.page.clear_backdrop();
                }
            }
            Some((kicker, item)) => {
                if self
                    .rendered
                    .borrow()
                    .as_ref()
                    .is_some_and(|(k, cur)| k == &kicker && cur.content_eq(&item))
                {
                    return;
                }
                *self.rendered.borrow_mut() = Some((kicker.clone(), item.clone()));
                self.render(api, &kicker, &item);
            }
        }
    }

    fn render(&self, api: &Api, kicker: &str, item: &BaseItemDto) {
        let Some(id) = item.id.clone().filter(|id| !id.is_empty()) else {
            return;
        };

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
        *self.target.borrow_mut() = Some((id, nav_name, item_type));
        self.page.set_backdrop_for_item(api, item);
        self.container.set_visible(true);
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

        let layout = HomeLayoutState::new(sections, make_shelf);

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
                if let (Some((id, name, kind)), Some(cb)) = (t, cb) {
                    cb(BaseItemDto {
                        id: Some(id),
                        name: Some(name),
                        type_field: Some(kind),
                        ..Default::default()
                    });
                }
            });
        }
        {
            let target = spotlight.target.clone();
            let nav = layout.navigate.clone();
            info_button.connect_clicked(move |_| {
                let t = target.borrow().clone();
                let cb = nav.borrow().clone();
                if let (Some((id, name, kind)), Some(cb)) = (t, cb) {
                    cb(id, name, kind);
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
        if self.layout.use_episode_images.replace(enabled) != enabled {
            let mut rendered = self.layout.rendered_items.borrow_mut();
            rendered.remove(CONTINUE_SECTION);
            rendered.remove(NEXT_SECTION);
        }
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
        self.refresh_with_views(None);
    }

    pub fn refresh_user_data_shelves(&self) {
        self.refresh_continue_watching();
        self.refresh_next_up();
    }

    pub fn refresh_with_views(&self, views: Option<Vec<BaseItemDto>>) {
        self.shelf_tasks.clear();
        self.refresh_continue_watching();
        self.refresh_next_up();
        self.refresh_latest_shelves(views);
    }

    pub fn refresh_latest_shelves(&self, views: Option<Vec<BaseItemDto>>) {
        let spotlight = self.spotlight.clone();
        refresh_latest_shelves(
            &self.libraries_slot,
            &self.shelf_tasks.downgrade(),
            &self.api,
            &self.layout,
            (POSTER_WIDTH, 326),
            Some(Rc::new(move |api, first| {
                spotlight.set_slot(api, 2, "RECENTLY ADDED", Some(first));
            })),
            views,
        );
    }

    fn refresh_continue_watching(&self) {
        let handles = self.continue_shelf.handles(&self.layout);
        handles.start_loading();
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        let spotlight = self.spotlight.clone();
        spawn_slot_collection(
            &self.continue_slot,
            &self.api,
            "home:continue",
            |api, _, _| async move { api.continue_watching(15).await },
            move |event| {
                match &event {
                    HomeItemsEvent::Cached(items) if !items.is_empty() => {
                        spotlight.set_slot(&api_card, 0, "CONTINUE WATCHING", items.first())
                    }
                    HomeItemsEvent::Fresh(Ok(items)) => {
                        spotlight.set_slot(&api_card, 0, "CONTINUE WATCHING", items.first())
                    }
                    _ => {}
                }
                populate_landscape_shelf(
                    &handles,
                    &api_card,
                    &layout,
                    event,
                    true,
                    LANDSCAPE_WIDTH,
                    " · ",
                );
            },
        );
    }

    fn refresh_next_up(&self) {
        let handles = self.next_shelf.handles(&self.layout);
        handles.start_loading();
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        let spotlight = self.spotlight.clone();
        spawn_slot_collection(
            &self.next_slot,
            &self.api,
            "home:next_up",
            |api, _, _| async move { api.next_up(15).await },
            move |event| {
                match &event {
                    HomeItemsEvent::Cached(items) if !items.is_empty() => {
                        spotlight.set_slot(&api_card, 1, "NEXT UP", items.first())
                    }
                    HomeItemsEvent::Fresh(Ok(items)) => {
                        spotlight.set_slot(&api_card, 1, "NEXT UP", items.first())
                    }
                    _ => {}
                }
                populate_landscape_shelf(
                    &handles,
                    &api_card,
                    &layout,
                    event,
                    false,
                    LANDSCAPE_WIDTH,
                    " · ",
                );
            },
        );
    }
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
