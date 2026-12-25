use std::rc::Rc;

use adw::gtk;
use adw::gtk::prelude::*;

use super::media_page::{
    meta_chip, meta_chip_accent, meta_chip_badge, meta_chip_rating, meta_separator, ArtworkFrame,
    MediaPage, PageLayout, PageLoad,
};
use crate::api::models::{BaseItemDto, UserDataChangeItem};
use crate::api::Api;
use crate::ui::async_image::AsyncImage;
use crate::ui::detail::DetailSeed;
use crate::ui::series::{SeriesCommonWidgets, SeriesController, SeriesHost, SeriesProgress};
use crate::ui::virtual_list::{EpisodeListStyle, EpisodeListView};
use crate::ui::{Navigate, Play};

pub struct SeriesView {
    pub widget: gtk::Box,
    inner: Rc<SeriesController<CleanSeriesHost>>,
}

struct CleanSeriesHost {
    page: MediaPage,
    poster: AsyncImage,
    title: gtk::Label,
    meta_chips: adw::WrapBox,
    overview: gtk::Label,
    overview_clamp: adw::Clamp,
}

fn section_heading(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.add_css_class("title-3");
    label.add_css_class("heading");
    label.add_css_class("media-section-title");
    label
}

impl SeriesHost for CleanSeriesHost {
    type Load = PageLoad;
    const WATCHED_ACTIVE_CLASS: &'static str = "media-watched-active";

    fn begin_load(&self, api: &Api, series_id: &str) -> PageLoad {
        self.page.begin(api, series_id)
    }

    fn is_current(&self, load: &PageLoad, api: &Api) -> bool {
        load.is_current(api)
    }

    fn set_title(&self, name: &str) {
        self.title.set_text(name);
    }

    fn reset_header(&self) {
        self.poster.clear();
    }

    fn apply_header(
        &self,
        api: &Api,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    ) {
        self.page.set_item(api, series);
        if let Some(id) = series.id.as_deref().filter(|id| !id.is_empty()) {
            self.poster
                .load_item_image(api, id, "Primary", series.image_tag("Primary"), 480);
        }
        self.title
            .set_text(series.name.as_deref().unwrap_or_default());
        self.populate_meta_chips(series, season_count, progress);
        let overview_text = series.overview.as_deref().unwrap_or("").trim();
        self.overview.set_text(overview_text);
        self.overview_clamp.set_visible(!overview_text.is_empty());
    }

    fn update_progress(
        &self,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    ) {
        self.populate_meta_chips(series, season_count, progress);
    }
}

impl CleanSeriesHost {
    fn populate_meta_chips(
        &self,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    ) {
        for child in crate::ui::children(&self.meta_chips) {
            self.meta_chips.remove(&child);
        }
        let mut count = 0usize;
        let mut push_item = |widget: &gtk::Label, with_dot: bool| {
            if count > 0 && with_dot {
                self.meta_chips.append(&meta_separator());
            }
            self.meta_chips.append(widget);
            count += 1;
        };

        if let Some(year) = series.production_year {
            push_item(&meta_chip(&year.to_string()), true);
        }
        if let Some(rating) = series.community_rating {
            push_item(&meta_chip_rating(rating), true);
        }
        if season_count > 0 {
            push_item(
                &meta_chip(&format!(
                    "{season_count} {}",
                    if season_count == 1 {
                        "Season"
                    } else {
                        "Seasons"
                    }
                )),
                true,
            );
        }
        if let Some(genres) = &series.genres {
            let joined: Vec<&str> = genres
                .iter()
                .map(String::as_str)
                .filter(|g| !g.is_empty())
                .take(3)
                .collect();
            if !joined.is_empty() {
                push_item(&meta_chip(&joined.join(", ")), true);
            }
        }
        if let Some(official) = series.official_rating.as_deref().filter(|r| !r.is_empty()) {
            push_item(&meta_chip_badge(official), false);
        }
        if let Some(p) = progress.filter(|p| p.total > 0) {
            if p.watched >= p.total {
                push_item(&meta_chip_accent("Watched"), true);
            } else if p.watched > 0 {
                push_item(
                    &meta_chip_accent(&format!("{} / {} watched", p.watched, p.total)),
                    true,
                );
            }
        }
        self.meta_chips.set_visible(count > 0);
    }
}

impl SeriesView {
    pub fn new(api: Api) -> Self {
        crate::ui::style::ensure_registered();

        let poster = AsyncImage::new();
        let wide_poster = ArtworkFrame::new(&poster.picture);
        wide_poster.set_shape(200, 2.0 / 3.0);
        wide_poster.set_min_width(200);
        let narrow_picture = gtk::Picture::new();
        poster
            .picture
            .bind_property("paintable", &narrow_picture, "paintable")
            .sync_create()
            .build();
        let narrow_poster = ArtworkFrame::new(&narrow_picture);
        narrow_poster.set_shape(160, 2.0 / 3.0);
        let poster_stack = gtk::Stack::new();
        poster_stack.set_hhomogeneous(false);
        poster_stack.set_vhomogeneous(false);
        poster_stack.set_halign(gtk::Align::Start);
        poster_stack.set_valign(gtk::Align::Center);
        poster_stack.add_named(&wide_poster, Some("wide"));
        poster_stack.add_named(&narrow_poster, Some("narrow"));
        poster_stack.set_visible_child_name("wide");

        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.add_css_class("title-1");

        let meta_chips = adw::WrapBox::new();
        meta_chips.set_child_spacing(8);
        meta_chips.set_line_spacing(8);
        meta_chips.set_halign(gtk::Align::Start);
        meta_chips.set_visible(false);

        let overview = gtk::Label::new(None);
        overview.set_xalign(0.0);
        overview.set_wrap(true);
        overview.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        overview.add_css_class("media-overview");
        let overview_clamp = adw::Clamp::new();
        overview_clamp.set_maximum_size(680);
        overview_clamp.set_tightening_threshold(680);
        overview_clamp.set_halign(gtk::Align::Start);
        overview_clamp.set_child(Some(&overview));
        overview_clamp.set_visible(false);

        let action = gtk::Button::new();
        action.add_css_class("suggested-action");
        action.add_css_class("pill");
        action.set_halign(gtk::Align::Start);
        action.set_valign(gtk::Align::Center);
        action.set_size_request(-1, 44);
        action.set_visible(false);

        let watched = gtk::Button::new();
        watched.add_css_class("circular");
        watched.set_halign(gtk::Align::Start);
        watched.set_valign(gtk::Align::Center);
        watched.set_size_request(44, 44);
        watched.set_visible(false);

        let actions = adw::WrapBox::new();
        actions.set_child_spacing(10);
        actions.set_line_spacing(10);
        actions.set_halign(gtk::Align::Start);
        actions.set_margin_top(6);
        actions.append(&action);
        actions.append(&watched);

        let info = gtk::Box::new(gtk::Orientation::Vertical, 10);
        info.set_hexpand(true);
        info.set_valign(gtk::Align::Center);
        info.append(&title);
        info.append(&meta_chips);
        info.append(&overview_clamp);
        info.append(&actions);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 28);
        header.set_hexpand(true);
        header.append(&poster_stack);
        header.append(&info);

        let seasons = adw::WrapBox::new();
        seasons.set_child_spacing(8);
        seasons.set_line_spacing(8);
        seasons.set_halign(gtk::Align::Start);
        let seasons_section = gtk::Box::new(gtk::Orientation::Vertical, 10);
        seasons_section.append(&section_heading("Seasons"));
        seasons_section.append(&seasons);

        let episodes_title = section_heading("Episodes");
        episodes_title.set_hexpand(true);
        let episodes_summary = gtk::Label::new(None);
        episodes_summary.set_xalign(1.0);
        episodes_summary.add_css_class("dim-label");
        episodes_summary.add_css_class("numeric");
        let episodes_header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        episodes_header.append(&episodes_title);
        episodes_header.append(&episodes_summary);

        let episodes = EpisodeListView::new(api.clone(), EpisodeListStyle::Clean);
        episodes.grid.set_margin_start(4);
        episodes.grid.set_margin_end(4);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.add_css_class("dim-label");

        let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
        content.set_margin_bottom(12);
        content.append(&seasons_section);
        content.append(&episodes_header);
        content.append(&status);

        let page = MediaPage::new_with_virtual_list(
            &header,
            &content,
            &episodes.grid,
            PageLayout::Illustrated(poster_stack),
        );
        page.connect_compact({
            let episodes = episodes.clone();
            move |is_compact| episodes.set_compact(is_compact)
        });

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.append(&page.widget);

        let inner = SeriesController::new(
            api,
            CleanSeriesHost {
                page,
                poster,
                title,
                meta_chips,
                overview,
                overview_clamp,
            },
            SeriesCommonWidgets {
                action,
                watched,
                seasons_section,
                seasons,
                episodes_summary,
                episodes,
                status,
                hide_empty_summary: false,
            },
        );
        Self { widget, inner }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        self.inner.set_open_item(cb);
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

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::ui::series::set_watched_icon;
    use crate::ui::set_play_button_content;
    use adw::glib;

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
        gtk::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://localhost", "test".into()));
        let view = SeriesView::new(api);
        set_play_button_content(&view.inner.action, "Play S1:E8");
        view.inner.action.set_visible(true);
        view.inner.watched.set_icon_name("view-reveal-symbolic");
        view.inner.watched.set_visible(true);
        view.inner
            .title
            .set_text("A series with a long title that should fit the header");
        view.inner
            .overview
            .set_text(&"A longer series description. ".repeat(30));
        view.inner.overview_clamp.set_visible(true);
        let window = gtk::Window::builder()
            .default_width(1300)
            .default_height(800)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        let _ = view
            .widget
            .first_child()
            .unwrap()
            .downcast::<adw::BreakpointBin>()
            .unwrap();
        let scroller = view.inner.page.scroll.clone();
        assert_eq!(scroller.height(), view.widget.height());
        assert!(view.inner.overview.width() <= 690);
        let wide = view.inner.overview.width();
        window.set_child(gtk::Widget::NONE);
        let narrow_container = adw::Clamp::new();
        narrow_container.set_maximum_size(420);
        narrow_container.set_tightening_threshold(420);
        narrow_container.set_child(Some(&view.widget));
        window.set_child(Some(&narrow_container));
        settle();
        // Drive the replacement root's layout even without a Broadway browser.
        narrow_container.allocate(window.width(), window.height(), -1, None);
        settle();
        let title_bounds = view.inner.title.compute_bounds(&view.widget).unwrap();
        let action_bounds = view.inner.action.compute_bounds(&view.widget).unwrap();
        assert!(
            action_bounds.y() >= title_bounds.y() + title_bounds.height(),
            "title {title_bounds:?}, action {action_bounds:?}, width {}",
            view.widget.width()
        );
        assert_eq!(
            view.inner.title.ellipsize(),
            gtk::pango::EllipsizeMode::None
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
    fn empty_series_keeps_compact_header_and_aligned_poster() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = SeriesView::new(api);
        view.inner.title.set_text("Тед Лассо");
        view.inner
            .overview
            .set_text("Тренер по американскому футболу неожиданно переезжает в Англию, чтобы возглавить профессиональный футбольный клуб.");
        view.inner.overview_clamp.set_visible(true);
        // No episodes: play action stays hidden while the circular watched toggle is visible.
        view.inner.action.set_visible(false);
        set_watched_icon(&view.inner.watched, true, "media-watched-active");
        view.inner.watched.set_visible(true);
        view.inner.status.set_text("No episodes available.");
        view.inner.status.set_visible(true);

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

        let title_bounds = view.inner.title.compute_bounds(&view.widget).unwrap();
        let watched_bounds = view.inner.watched.compute_bounds(&view.widget).unwrap();
        let seasons_bounds = view
            .inner
            .seasons_section
            .compute_bounds(&view.widget)
            .unwrap();
        let header_height = seasons_bounds.y() - title_bounds.y();
        assert!(
            header_height < 420.0,
            "empty series header inflated vertically: header_height={header_height}, title={title_bounds:?}, watched={watched_bounds:?}, seasons={seasons_bounds:?}"
        );
        assert!(
            seasons_bounds.y() - (watched_bounds.y() + watched_bounds.height()) < 260.0,
            "excessive empty gap between hero actions and seasons: watched={watched_bounds:?}, seasons={seasons_bounds:?}"
        );
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn series_poster_keeps_full_width_beside_wrapping_overview_and_stacks_below_760() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = SeriesView::new(api);
        view.inner.title.set_text("Гангстерленд");
        view.inner.overview.set_text(
            "Харриганы и Стивенсоны, две враждующие лондонские криминальные семьи, вступают в схватку, которая грозит обрушением империй и разрушением жизней. Под перекрёстный огонь попадает Гарри Да Соуза.",
        );
        view.inner.overview_clamp.set_visible(true);
        set_play_button_content(&view.inner.action, "Resume: S1E05");
        view.inner.action.set_visible(true);
        view.inner.watched.set_icon_name("view-reveal-symbolic");
        view.inner.watched.set_visible(true);

        // At 800px (above the 760px breakpoint), the poster stays full 200px while the overview wraps.
        let window = gtk::Window::builder()
            .default_width(800)
            .default_height(900)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        window.allocate(800, 900, -1, None);
        view.widget.allocate(800, 900, -1, None);
        settle();

        let poster_wide = view
            .inner
            .poster
            .picture
            .parent()
            .unwrap()
            .compute_bounds(&view.widget)
            .unwrap();
        let title_wide = view.inner.title.compute_bounds(&view.widget).unwrap();
        let overview_wide = view.inner.overview.compute_bounds(&view.widget).unwrap();
        assert!(
            poster_wide.width() >= 199.0,
            "wide poster was squashed beside overview: poster={poster_wide:?}, overview={overview_wide:?}"
        );
        assert!(
            title_wide.x() >= poster_wide.x() + poster_wide.width(),
            "at 800px poster should sit beside the title: poster={poster_wide:?}, title={title_wide:?}"
        );
        assert!(
            overview_wide.width() < 560.0,
            "overview should wrap instead of squeezing the poster: overview={overview_wide:?}"
        );

        // At 700px (below the 760px breakpoint), the poster stacks cleanly on top.
        window.set_child(gtk::Widget::NONE);
        let narrow = adw::Clamp::new();
        narrow.set_maximum_size(700);
        narrow.set_tightening_threshold(700);
        narrow.set_child(Some(&view.widget));
        window.set_child(Some(&narrow));
        narrow.allocate(700, 900, -1, None);
        settle();
        narrow.allocate(700, 900, -1, None);
        settle();

        let poster_stack = view
            .inner
            .poster
            .picture
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .downcast::<gtk::Stack>()
            .unwrap();
        assert_eq!(
            poster_stack.visible_child_name().as_deref(),
            Some("narrow"),
            "at 700px series page should switch to top-stacked narrow poster"
        );
        let poster_stacked = poster_stack.compute_bounds(&view.widget).unwrap();
        let title_stacked = view.inner.title.compute_bounds(&view.widget).unwrap();
        assert!(
            poster_stacked.width() >= 159.0,
            "stacked poster should keep a comfortable width: poster={poster_stacked:?}"
        );
        assert!(
            title_stacked.y() >= poster_stacked.y() + poster_stacked.height(),
            "at 700px title should sit below the stacked poster: poster={poster_stacked:?}, title={title_stacked:?}"
        );
        window.close();
    }
}
