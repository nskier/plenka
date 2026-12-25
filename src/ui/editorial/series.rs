use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;

use super::media_page::{
    make_spec_strip, populate_spec_strip, wrap_details_column, EditorialBand, EditorialSection,
    HeroTitle, MediaPage,
};
use super::season::{CompactThumbnails, EpisodeRowMedia};
use crate::api::models::{BaseItemDto, UserDataChangeItem};
use crate::api::Api;
use crate::ui::detail::DetailSeed;
use crate::ui::media::{fully_watched, WatchedIndicator};
use crate::ui::series::{SeriesCommonWidgets, SeriesController, SeriesHost, SeriesProgress};
use crate::ui::{Navigate, Play};

pub struct SeriesView {
    pub widget: gtk::Box,
    inner: Rc<SeriesController<EditorialHost>>,
}

struct EditorialHost {
    page: MediaPage,
    compact_thumbs: CompactThumbnails,
    hero_title: HeroTitle,
    subtitle: gtk::Label,
    spec_strip: adw::WrapBox,
    about_band: gtk::Box,
    overview: gtk::Label,
    tags: gtk::Label,
    episodes: gtk::FlowBox,
}

pub(super) fn set_watched_icon(button: &gtk::Button, watched: bool) {
    crate::ui::series::set_watched_icon(button, watched, "editorial-watched-active");
}

pub(super) fn configure_watched_button_with_change(
    button: &gtk::Button,
    api: &Api,
    item: &BaseItemDto,
    on_change: Option<Rc<dyn Fn(bool)>>,
) -> (Rc<Cell<bool>>, Option<glib::SignalHandlerId>) {
    crate::ui::series::configure_watched_button(
        button,
        api,
        item,
        "editorial-watched-active",
        on_change,
        None,
    )
}

impl SeriesView {
    pub fn new(api: Api) -> Self {
        crate::ui::style::ensure_registered();

        let hero_title = HeroTitle::new();

        let subtitle = gtk::Label::new(None);
        subtitle.set_xalign(0.0);
        subtitle.set_wrap(true);
        subtitle.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        subtitle.add_css_class("editorial-subtitle");
        subtitle.set_visible(false);

        let action = gtk::Button::new();
        action.add_css_class("editorial-play-pill");
        action.set_halign(gtk::Align::Start);
        action.set_valign(gtk::Align::Center);
        action.set_cursor_from_name(Some("pointer"));
        action.set_visible(false);

        let watched = gtk::Button::new();
        watched.add_css_class("editorial-glass-icon");
        watched.set_halign(gtk::Align::Start);
        watched.set_valign(gtk::Align::Center);
        watched.set_cursor_from_name(Some("pointer"));
        watched.set_visible(false);

        let actions = adw::WrapBox::new();
        actions.set_child_spacing(10);
        actions.set_line_spacing(10);
        actions.set_halign(gtk::Align::Start);
        actions.set_margin_top(10);
        actions.append(&action);
        actions.append(&watched);

        let hero = gtk::Box::new(gtk::Orientation::Vertical, 10);
        hero.set_hexpand(true);
        hero.append(&hero_title.widget);
        hero.append(&subtitle);
        hero.append(&actions);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let page = MediaPage::new(&hero, &body);
        hero_title.bind_responsive(&page);
        let compact_thumbs = CompactThumbnails::new(&page);

        let details = gtk::Box::new(gtk::Orientation::Vertical, 0);
        details.set_hexpand(true);

        let spec_strip = make_spec_strip(&page);
        details.append(&spec_strip);

        // ABOUT editorial band
        let overview = gtk::Label::new(None);
        overview.set_xalign(0.0);
        overview.set_hexpand(true);
        overview.set_wrap(true);
        overview.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        overview.add_css_class("editorial-lead-copy");

        let tags = gtk::Label::new(None);
        tags.set_xalign(0.0);
        tags.set_wrap(true);
        tags.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        tags.add_css_class("editorial-tags");
        tags.set_visible(false);

        let overview_clamp = adw::Clamp::new();
        overview_clamp.set_maximum_size(860);
        overview_clamp.set_tightening_threshold(860);
        overview_clamp.set_halign(gtk::Align::Start);
        overview_clamp.set_child(Some(&overview));

        let about_col = gtk::Box::new(gtk::Orientation::Vertical, 0);
        about_col.set_hexpand(true);
        about_col.append(&overview_clamp);
        about_col.append(&tags);

        let about_band = EditorialBand::new(&page, "ABOUT", &about_col);
        about_band.widget.set_visible(false);
        details.append(&about_band.widget);

        body.append(&wrap_details_column(&details));

        // SEASONS full-width section
        let seasons = adw::WrapBox::new();
        seasons.set_child_spacing(8);
        seasons.set_line_spacing(8);
        seasons.set_halign(gtk::Align::Start);
        seasons.set_hexpand(true);
        let seasons_band = EditorialSection::new("SEASONS", None::<&gtk::Widget>, &seasons);
        seasons_band.widget.set_visible(false);
        body.append(&seasons_band.widget);

        // EPISODES full-width section with inline right-aligned summary
        let episodes_summary = gtk::Label::new(None);
        episodes_summary.set_xalign(1.0);
        episodes_summary.add_css_class("editorial-dim-text");
        episodes_summary.add_css_class("numeric");
        episodes_summary.set_visible(false);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.add_css_class("editorial-dim-text");

        let episodes = gtk::FlowBox::new();
        episodes.set_selection_mode(gtk::SelectionMode::None);
        episodes.set_homogeneous(true);
        episodes.set_min_children_per_line(1);
        episodes.set_max_children_per_line(2);
        episodes.set_column_spacing(28);
        episodes.set_row_spacing(4);
        episodes.set_halign(gtk::Align::Fill);
        episodes.set_valign(gtk::Align::Start);
        episodes.add_css_class("episode-list");
        {
            let episodes_weak = episodes.downgrade();
            page.connect_large_screen(move |large| {
                if let Some(ep) = episodes_weak.upgrade() {
                    ep.set_max_children_per_line(if large { 2 } else { 1 });
                }
            });
        }

        let episodes_col = gtk::Box::new(gtk::Orientation::Vertical, 10);
        episodes_col.set_hexpand(true);
        episodes_col.append(&status);
        episodes_col.append(&episodes);

        let episodes_band =
            EditorialSection::new("EPISODES", Some(&episodes_summary), &episodes_col);
        body.append(&episodes_band.widget);

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.append(&page.widget);

        let episodes_widget: gtk::Widget = episodes.clone().upcast();
        let inner = SeriesController::new(
            api,
            EditorialHost {
                page,
                compact_thumbs,
                hero_title,
                subtitle,
                spec_strip,
                about_band: about_band.widget,
                overview,
                tags,
                episodes,
            },
            SeriesCommonWidgets {
                action,
                watched,
                seasons_section: seasons_band.widget,
                seasons,
                episodes_summary,
                episodes_widget,
                status,
                hide_empty_summary: true,
            },
        );
        Self { widget, inner }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        self.inner.set_open_item(cb);
    }

    pub fn page(&self) -> &MediaPage {
        &self.inner.page
    }

    pub fn set_play_item(&self, cb: Play) {
        self.inner.set_play_item(cb);
    }

    pub fn load(&self, series_id: &str, name: &str) {
        self.inner.load(series_id, name);
    }

    pub fn load_and_play(&self, series_id: &str, name: &str) {
        self.inner.load_and_play(series_id, name);
    }

    pub fn refresh(&self, series_id: &str, name: &str) {
        self.inner.refresh(series_id, name);
    }

    pub(crate) fn episode_seed(&self, episode_id: &str) -> Option<DetailSeed> {
        self.inner.episode_seed(episode_id)
    }

    pub fn apply_user_data_updates(&self, updates: &[UserDataChangeItem]) -> bool {
        self.inner.apply_user_data_updates(updates)
    }
}

impl SeriesHost for EditorialHost {
    type Load = super::media_page::PageLoad;
    const WATCHED_ACTIVE_CLASS: &'static str = "editorial-watched-active";

    fn begin_load(&self, api: &Api, series_id: &str) -> Self::Load {
        self.page.begin(api, series_id)
    }

    fn is_current(&self, load: &Self::Load, api: &Api) -> bool {
        load.is_current(api)
    }

    fn set_title(&self, name: &str) {
        self.hero_title.set_text(name);
    }

    fn reset_header(&self) {
        self.hero_title.clear_logo();
    }

    fn apply_header(
        &self,
        api: &Api,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    ) {
        self.page.set_item(api, series);
        self.hero_title
            .set_text(series.name.as_deref().unwrap_or_default());
        self.hero_title.load_logo_for_item(api, series);
        let sub = series_subtitle(series);
        self.subtitle.set_text(&sub);
        self.subtitle.set_visible(!sub.is_empty());
        let overview_text = series.overview.as_deref().unwrap_or("").trim();
        self.overview.set_text(overview_text);
        let tags_text = series_tags(series);
        self.tags.set_text(&tags_text);
        self.tags.set_visible(!tags_text.is_empty());
        self.about_band
            .set_visible(!overview_text.is_empty() || !tags_text.is_empty());
        self.populate_specs(series, season_count, progress);
    }

    fn update_progress(
        &self,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    ) {
        self.populate_specs(series, season_count, progress);
    }

    fn clear_episodes(&self) {
        self.compact_thumbs.clear();
        for child in crate::ui::children(&self.episodes) {
            self.episodes.remove(&child);
        }
    }

    fn render_episodes(
        &self,
        api: &Api,
        items: Vec<BaseItemDto>,
        navigate: Option<Navigate>,
        on_watch_change: Rc<dyn Fn(String, bool)>,
        indicators: &RefCell<HashMap<String, WatchedIndicator>>,
    ) {
        let image_width = super::season::episode_image_width(&items);
        let image_aspect_ratio = super::season::episode_image_aspect_ratio(&items);
        for item in items {
            let indicator = WatchedIndicator::new(fully_watched(&item));
            if let Some(id) = &item.id {
                indicators
                    .borrow_mut()
                    .insert(id.clone(), indicator.clone());
            }
            self.episodes.insert(
                &super::season::episode_row(
                    api,
                    &item,
                    navigate.clone(),
                    EpisodeRowMedia {
                        image_width,
                        image_aspect_ratio,
                        compact_thumbs: Some(&self.compact_thumbs),
                        on_watch_change: Some(on_watch_change.clone()),
                        indicator: Some(indicator),
                    },
                ),
                -1,
            );
        }
    }
}

impl EditorialHost {
    fn populate_specs(
        &self,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    ) {
        let mut specs: Vec<(String, String)> = Vec::new();
        if let Some(studio) = series
            .studios
            .as_ref()
            .and_then(|s| s.first())
            .and_then(|s| s.name.as_deref())
            .filter(|s| !s.is_empty())
        {
            specs.push(("NETWORK".into(), studio.to_string()));
        }
        if let Some(year) = series.production_year {
            specs.push(("PREMIERED".into(), year.to_string()));
        }
        if let Some(rating) = series.community_rating {
            specs.push(("RATING".into(), format!("★ {rating:.1}")));
        }
        if season_count > 0 {
            specs.push(("SEASONS".into(), season_count.to_string()));
        }
        if let Some(progress) = progress.filter(|p| p.total > 0) {
            specs.push(("EPISODES".into(), progress.total.to_string()));
            specs.push((
                "PROGRESS".into(),
                if progress.watched >= progress.total {
                    "Watched".to_string()
                } else {
                    format!("{} / {}", progress.watched, progress.total)
                },
            ));
        }
        if let Some(official) = series.official_rating.as_deref().filter(|r| !r.is_empty()) {
            specs.push(("CONTENT".into(), official.to_string()));
        }
        populate_spec_strip(&self.spec_strip, &specs);
    }
}

fn series_subtitle(series: &BaseItemDto) -> String {
    let mut parts = Vec::new();
    if let Some(studio) = series
        .studios
        .as_ref()
        .and_then(|s| s.first())
        .and_then(|s| s.name.as_deref())
        .filter(|s| !s.is_empty())
    {
        parts.push(studio.to_string());
    }
    if let Some(year) = series.production_year {
        parts.push(year.to_string());
    }
    if let Some(genres) = &series.genres {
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
}

fn series_tags(series: &BaseItemDto) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(genres) = &series.genres {
        for g in genres.iter().filter(|g| !g.is_empty()).take(4) {
            parts.push(g.to_uppercase());
        }
    }
    if let Some(official) = series.official_rating.as_deref().filter(|r| !r.is_empty()) {
        parts.push(official.to_uppercase());
    }
    parts.join("   /   ")
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::ui::set_play_button_content;

    fn settle() {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn series_scroll_viewport_fills_window() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://localhost", "test".into()));
        let view = SeriesView::new(api);
        set_play_button_content(&view.inner.action, "Play S1:E8");
        view.inner.action.set_visible(true);
        view.inner.watched.set_icon_name("view-reveal-symbolic");
        view.inner.watched.set_visible(true);
        view.inner
            .hero_title
            .set_text("A series with a long title that should fit the header");
        view.inner
            .overview
            .set_text(&"A longer series description. ".repeat(30));
        view.inner.about_band.set_visible(true);
        let window = gtk::Window::builder()
            .default_width(1300)
            .default_height(800)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        let scroller = view.inner.page.scroll.clone();
        assert_eq!(scroller.height(), view.widget.height());
        let wide = view.inner.overview.width();
        window.set_child(gtk::Widget::NONE);
        let narrow_container = adw::Clamp::new();
        narrow_container.set_maximum_size(420);
        narrow_container.set_tightening_threshold(420);
        narrow_container.set_child(Some(&view.widget));
        window.set_child(Some(&narrow_container));
        settle();
        narrow_container.allocate(window.width(), window.height(), -1, None);
        settle();
        let title_bounds = view
            .inner
            .hero_title
            .label()
            .compute_bounds(&view.widget)
            .unwrap();
        let action_bounds = view.inner.action.compute_bounds(&view.widget).unwrap();
        assert!(
            action_bounds.y() >= title_bounds.y() + title_bounds.height(),
            "title {title_bounds:?}, action {action_bounds:?}, width {}",
            view.widget.width()
        );
        let watched_bounds = view.inner.watched.compute_bounds(&view.widget).unwrap();
        assert_eq!(watched_bounds.width(), watched_bounds.height());
        assert_eq!(watched_bounds.height(), action_bounds.height());
        assert!(
            view.inner.overview.width() < wide,
            "content: {}, previous: {wide}, window: {}",
            view.inner.overview.width(),
            window.width()
        );
        assert_eq!(
            scroller.hadjustment().upper(),
            scroller.hadjustment().page_size()
        );
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn empty_series_keeps_compact_editorial_hero() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = SeriesView::new(api);
        view.inner.hero_title.set_text("Тед Лассо");
        view.inner
            .overview
            .set_text("Тренер по американскому футболу переезжает в Англию.");
        view.inner.about_band.set_visible(true);
        view.inner.action.set_visible(false);
        set_watched_icon(&view.inner.watched, true);
        view.inner.watched.set_visible(true);
        view.inner.status.set_text("No episodes available.");
        view.inner.status.set_visible(true);

        // Apply a deep crimson backdrop to verify dark-canvas polarity auto-switches.
        let crimson = glib::Bytes::from_owned([172u8, 34, 28, 255].repeat(320 * 180));
        let texture = gtk::gdk::MemoryTexture::new(
            320,
            180,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &crimson,
            320 * 4,
        );
        view.inner.page.set_test_backdrop(&texture.upcast());

        let window = gtk::Window::builder()
            .default_width(1280)
            .default_height(1500)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        window.allocate(1280, 1500, -1, None);
        view.widget.allocate(1280, 1500, -1, None);
        settle();

        assert!(
            view.inner.page.widget.has_css_class("canvas-dark"),
            "deep crimson backdrop should activate dark editorial polarity"
        );
        let title_bounds = view
            .inner
            .hero_title
            .label()
            .compute_bounds(&view.widget)
            .unwrap();
        let about_bounds = view.inner.about_band.compute_bounds(&view.widget).unwrap();
        assert!(
            about_bounds.y() - title_bounds.y() < 320.0,
            "empty series hero inflated vertically: title={title_bounds:?}, about={about_bounds:?}"
        );
        window.close();
    }
}
