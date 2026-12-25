use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use adw::gtk;
use adw::gtk::prelude::*;

use super::media_page::{HeroTitle, MediaPage};
use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::card;
use crate::ui::home::{
    populate_landscape_shelf, refresh_latest_shelves, scroll_step, spawn_slot_collection,
    HomeItemsEvent, HomeLayoutState, LatestSpotlight, Shelf, CONTINUE_SECTION, NEXT_SECTION,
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

type SpotlightEntry = Option<(&'static str, BaseItemDto)>;

#[derive(Default)]
struct SpotlightState {
    settled_mask: u8, // bit 0: Continue Watching, bit 1: Next Up
    latest_known: bool,
    latest_expected: HashSet<String>,
    latest_settled: HashSet<String>,
    latest_order: Vec<(String, BaseItemDto)>,
    slots: [SpotlightEntry; 3],
    rendered: SpotlightEntry,
}

impl SpotlightState {
    fn latest_all_settled(&self) -> bool {
        self.latest_known && self.latest_expected.is_subset(&self.latest_settled)
    }

    fn reset_latest(&mut self) {
        self.latest_known = false;
        self.latest_expected.clear();
        self.latest_settled.clear();
        self.latest_order.clear();
        self.slots[2] = None;
    }
}

#[derive(Clone)]
struct HeroSpotlight {
    page: MediaPage,
    container: gtk::Box,
    kicker: gtk::Label,
    title: HeroTitle,
    subtitle: gtk::Label,
    play_button: gtk::Button,
    state: Rc<RefCell<SpotlightState>>,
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
            state: Rc::new(RefCell::new(SpotlightState::default())),
            target: Rc::new(RefCell::new(None)),
        }
    }

    fn begin_refresh(&self) {
        let mut s = self.state.borrow_mut();
        s.settled_mask = 0;
        s.slots = [None, None, None];
        s.reset_latest();
    }

    fn begin_user_data_refresh(&self) {
        let mut s = self.state.borrow_mut();
        s.settled_mask = 0;
        s.slots[0] = None;
        s.slots[1] = None;
    }

    fn begin_latest_refresh(&self) {
        self.state.borrow_mut().reset_latest();
    }

    fn clear_display(&self) {
        *self.target.borrow_mut() = None;
        self.container.set_visible(false);
        self.title.clear_logo();
        self.page.clear_backdrop();
    }

    fn reset(&self) {
        *self.state.borrow_mut() = SpotlightState::default();
        self.clear_display();
    }

    fn set_expected_latest(&self, api: &Api, expected: HashSet<String>) {
        {
            let mut s = self.state.borrow_mut();
            s.latest_known = true;
            s.latest_expected = expected;
        }
        self.commit_if_ready(api);
    }

    fn settle_priority(
        &self,
        api: &Api,
        priority: usize,
        kicker: &'static str,
        item: Option<&BaseItemDto>,
        is_fresh: bool,
    ) {
        if priority >= 2 {
            return;
        }
        {
            let mut s = self.state.borrow_mut();
            let valid = item
                .filter(|i| i.id.as_deref().is_some_and(|id| !id.is_empty()))
                .map(|i| (kicker, i.clone()));
            if is_fresh {
                s.settled_mask |= 1 << priority;
                s.slots[priority] = valid;
            } else if valid.is_some() {
                s.slots[priority] = valid;
            }
        }
        self.commit_if_ready(api);
    }

    fn settle_latest(&self, api: &Api, view_id: &str, item: Option<&BaseItemDto>, is_fresh: bool) {
        {
            let mut s = self.state.borrow_mut();
            if is_fresh {
                s.latest_settled.insert(view_id.to_string());
            }
            let valid = item
                .filter(|i| i.id.as_deref().is_some_and(|id| !id.is_empty()))
                .cloned();
            if let Some(pos) = s.latest_order.iter().position(|(id, _)| id == view_id) {
                if let Some(next) = valid {
                    s.latest_order[pos].1 = next;
                } else if is_fresh {
                    s.latest_order.remove(pos);
                }
            } else if let Some(next) = valid {
                s.latest_order.push((view_id.to_string(), next));
            }
            s.slots[2] = s
                .latest_order
                .first()
                .map(|(_, item)| ("RECENTLY ADDED", item.clone()));
        }
        self.commit_if_ready(api);
    }

    fn commit_if_ready(&self, api: &Api) {
        enum Action {
            Render(&'static str, Box<BaseItemDto>),
            Clear,
            Wait,
        }
        let action = {
            let mut s = self.state.borrow_mut();
            if let Some((priority, (kicker, item))) = s
                .slots
                .iter()
                .enumerate()
                .find_map(|(p, slot)| slot.clone().map(|v| (p, v)))
            {
                let needed = (1u8 << priority) - 1;
                if (s.settled_mask & needed) == needed {
                    if s.rendered
                        .as_ref()
                        .is_some_and(|(k, cur)| *k == kicker && cur.content_eq(&item))
                    {
                        Action::Wait
                    } else {
                        s.rendered = Some((kicker, item.clone()));
                        Action::Render(kicker, Box::new(item))
                    }
                } else {
                    Action::Wait
                }
            } else if s.settled_mask == 0b11 && s.latest_all_settled() {
                if s.rendered.take().is_some() {
                    Action::Clear
                } else {
                    Action::Wait
                }
            } else {
                Action::Wait
            }
        };
        match action {
            Action::Render(kicker, item) => self.render(api, kicker, &item),
            Action::Clear => self.clear_display(),
            Action::Wait => {}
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
        self.spotlight.begin_user_data_refresh();
        self.refresh_continue_watching();
        self.refresh_next_up();
    }

    pub fn refresh_with_views(&self, views: Option<Vec<BaseItemDto>>) {
        self.shelf_tasks.clear();
        self.spotlight.begin_refresh();
        self.refresh_continue_watching();
        self.refresh_next_up();
        self.refresh_latest_shelves_inner(views);
    }

    pub fn refresh_latest_shelves(&self, views: Option<Vec<BaseItemDto>>) {
        self.spotlight.begin_latest_refresh();
        self.refresh_latest_shelves_inner(views);
    }

    fn refresh_latest_shelves_inner(&self, views: Option<Vec<BaseItemDto>>) {
        let spotlight_views = self.spotlight.clone();
        let spotlight_shelf = self.spotlight.clone();
        refresh_latest_shelves(
            &self.libraries_slot,
            &self.shelf_tasks.downgrade(),
            &self.api,
            &self.layout,
            (POSTER_WIDTH, 326),
            Some(LatestSpotlight {
                on_views_settled: Rc::new(move |api, expected| {
                    spotlight_views.set_expected_latest(api, expected);
                }),
                on_shelf_event: Rc::new(move |api, view_id, first, is_fresh| {
                    spotlight_shelf.settle_latest(api, view_id, first, is_fresh);
                }),
            }),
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
                    HomeItemsEvent::Cached(items) if !items.is_empty() => spotlight
                        .settle_priority(&api_card, 0, "CONTINUE WATCHING", items.first(), false),
                    HomeItemsEvent::Fresh(Ok(items)) => spotlight.settle_priority(
                        &api_card,
                        0,
                        "CONTINUE WATCHING",
                        items.first(),
                        true,
                    ),
                    HomeItemsEvent::Fresh(Err(_)) => {
                        spotlight.settle_priority(&api_card, 0, "CONTINUE WATCHING", None, true)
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
                        spotlight.settle_priority(&api_card, 1, "NEXT UP", items.first(), false)
                    }
                    HomeItemsEvent::Fresh(Ok(items)) => {
                        spotlight.settle_priority(&api_card, 1, "NEXT UP", items.first(), true)
                    }
                    HomeItemsEvent::Fresh(Err(_)) => {
                        spotlight.settle_priority(&api_card, 1, "NEXT UP", None, true)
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

#[cfg(test)]
mod spotlight_tests {
    use super::*;
    use crate::api::session_contract_tests::{read_request, respond};
    use crate::ui::runtime;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::watch;

    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    fn pump_until(timeout: Duration, cond: impl Fn() -> bool) {
        let ctx = adw::glib::MainContext::default();
        let end = Instant::now() + timeout;
        while Instant::now() < end && !cond() {
            while ctx.pending() {
                ctx.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cond(), "timed out waiting for GTK condition");
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn hero_spotlight_waits_for_higher_priority_shelves_before_downloading_artwork() {
        let tmp = std::env::temp_dir().join(format!("plenka-hero-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("XDG_CACHE_HOME", &tmp);
        adw::init().unwrap();
        let listener = runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (rel_tx, rel_rx) = watch::channel(false);
        let (latest_hit, empty_hi) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let imgs = Arc::new(Mutex::new(Vec::<String>::new()));

        let (lh, eh, im) = (latest_hit.clone(), empty_hi.clone(), imgs.clone());
        let server = runtime().spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let (mut rel, lh, eh, im) = (rel_rx.clone(), lh.clone(), eh.clone(), im.clone());
                runtime().spawn(async move {
                    let t = read_request(&mut s).await.target;
                    if t.contains("/Images/") {
                        if t.contains("/Backdrop") || t.contains("/Logo") {
                            im.lock().unwrap().push(t);
                        }
                        let h = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", PNG.len());
                        let _ = s.write_all(h.as_bytes()).await;
                        let _ = s.write_all(PNG).await;
                        return;
                    }
                    let body = if t.contains("/Views") {
                        r#"{"Items":[{"Id":"lib-m","Name":"Movies","Type":"CollectionFolder","CollectionType":"movies"}]}"#
                    } else if t.contains("ParentId=lib-m") {
                        lh.store(true, Ordering::SeqCst);
                        r#"{"Items":[{"Id":"latest-1","Name":"Latest","Type":"Movie","BackdropImageTags":["b1"],"ImageTags":{"Primary":"p1","Logo":"l1"}}]}"#
                    } else if t.contains("/Items/Resume") || t.contains("Filters=IsResumable") {
                        let _ = rel.wait_for(|v| *v).await;
                        if eh.load(Ordering::SeqCst) {
                            r#"{"Items":[]}"#
                        } else {
                            r#"{"Items":[{"Id":"cw-1","Name":"CW","Type":"Movie","BackdropImageTags":["b2"],"ImageTags":{"Primary":"p2","Logo":"l2"}}]}"#
                        }
                    } else if t.contains("/Shows/NextUp") {
                        let _ = rel.wait_for(|v| *v).await;
                        r#"{"Items":[]}"#
                    } else {
                        r#"{"Items":[]}"#
                    };
                    respond(&mut s, body).await;
                });
            }
        });

        let (api, _) = Api::new(crate::api::Client::new(&base, "test".into()));
        let mut s = api.snapshot();
        (s.user_id, s.token) = (Some("u1".into()), Some("t1".into()));
        api.set_session(s);
        let home = HomeView::new(api);

        home.refresh();
        pump_until(Duration::from_secs(5), || latest_hit.load(Ordering::SeqCst));
        let wait = Instant::now() + Duration::from_millis(100);
        pump_until(Duration::from_secs(1), || Instant::now() >= wait);
        assert!(imgs.lock().unwrap().is_empty());

        let _ = rel_tx.send(true);
        pump_until(Duration::from_secs(5), || imgs.lock().unwrap().len() == 2);
        assert!(imgs
            .lock()
            .unwrap()
            .iter()
            .all(|p| p.contains("/Items/cw-1/")));

        imgs.lock().unwrap().clear();
        let _ = rel_tx.send(false);
        latest_hit.store(false, Ordering::SeqCst);
        empty_hi.store(true, Ordering::SeqCst);
        home.refresh();
        pump_until(Duration::from_secs(5), || latest_hit.load(Ordering::SeqCst));
        let _ = rel_tx.send(true);
        pump_until(Duration::from_secs(5), || imgs.lock().unwrap().len() == 2);
        assert!(imgs
            .lock()
            .unwrap()
            .iter()
            .all(|p| p.contains("/Items/latest-1/")));
        server.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
