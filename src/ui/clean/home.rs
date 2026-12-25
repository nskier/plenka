use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::home::{
    populate_landscape_shelf, refresh_latest_shelves, scroll_step, spawn_slot_collection,
    HomeLayoutState, Shelf, CONTINUE_SECTION, NEXT_SECTION,
};
use crate::ui::task::{TaskGroup, TaskSlot};
use crate::ui::{Navigate, Play};

const LANDSCAPE_WIDTH: i32 = 360;
const POSTER_WIDTH: i32 = 180;

pub struct HomeView {
    pub widget: gtk::Box,
    api: Api,
    layout: HomeLayoutState,
    continue_shelf: Shelf,
    next_shelf: Shelf,
    continue_slot: TaskSlot,
    next_slot: TaskSlot,
    libraries_slot: TaskSlot,
    shelf_tasks: TaskGroup,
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

        let layout = HomeLayoutState::new(sections, make_shelf);

        HomeView {
            widget: page,
            api,
            layout,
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
        refresh_latest_shelves(
            &self.libraries_slot,
            &self.shelf_tasks.downgrade(),
            &self.api,
            &self.layout,
            (POSTER_WIDTH, 310),
            None,
            views,
        );
    }

    fn refresh_continue_watching(&self) {
        let handles = self.continue_shelf.handles(&self.layout);
        handles.start_loading();
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        spawn_slot_collection(
            &self.continue_slot,
            &self.api,
            "home:continue",
            |api, _, _| async move { api.continue_watching(15).await },
            move |event| {
                populate_landscape_shelf(
                    &handles,
                    &api_card,
                    &layout,
                    event,
                    true,
                    LANDSCAPE_WIDTH,
                    " - ",
                )
            },
        );
    }

    fn refresh_next_up(&self) {
        let handles = self.next_shelf.handles(&self.layout);
        handles.start_loading();
        let api_card = self.api.clone();
        let layout = self.layout.clone();
        spawn_slot_collection(
            &self.next_slot,
            &self.api,
            "home:next_up",
            |api, _, _| async move { api.next_up(15).await },
            move |event| {
                populate_landscape_shelf(
                    &handles,
                    &api_card,
                    &layout,
                    event,
                    false,
                    LANDSCAPE_WIDTH,
                    " - ",
                )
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
