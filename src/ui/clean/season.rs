use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use adw::gtk;
use adw::gtk::prelude::*;

use super::media_page::{
    meta_chip, meta_chip_accent, meta_separator, ArtworkFrame, MediaPage, PageLayout,
};
use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::async_image::AsyncImage;
use crate::ui::media::fully_watched;
use crate::ui::season::{run_season_load, RenderedSeason};
use crate::ui::virtual_list::{EpisodeListStyle, EpisodeListView};
use crate::ui::Navigate;

pub struct SeasonView {
    pub widget: gtk::Box,
    api: Api,
    page: MediaPage,
    poster: AsyncImage,
    breadcrumb: gtk::Button,
    breadcrumb_label: gtk::Label,
    series_target: Rc<RefCell<Option<(String, String)>>>,
    title: gtk::Label,
    meta_chips: adw::WrapBox,
    episodes_summary: gtk::Label,
    episodes: EpisodeListView,
    spinner: gtk::Spinner,
    navigate: Rc<RefCell<Option<Navigate>>>,
    rendered: RenderedSeason,
}

impl SeasonView {
    pub fn new(api: Api) -> Self {
        crate::ui::style::ensure_registered();

        let poster = AsyncImage::new();
        let wide_poster = ArtworkFrame::new(&poster.picture);
        wide_poster.set_shape(180, 2.0 / 3.0);
        wide_poster.set_min_width(180);
        let narrow_picture = gtk::Picture::new();
        poster
            .picture
            .bind_property("paintable", &narrow_picture, "paintable")
            .sync_create()
            .build();
        let narrow_poster = ArtworkFrame::new(&narrow_picture);
        narrow_poster.set_shape(150, 2.0 / 3.0);
        let poster_stack = gtk::Stack::new();
        poster_stack.set_hhomogeneous(false);
        poster_stack.set_vhomogeneous(false);
        poster_stack.set_halign(gtk::Align::Start);
        poster_stack.set_valign(gtk::Align::Center);
        poster_stack.add_named(&wide_poster, Some("wide"));
        poster_stack.add_named(&narrow_poster, Some("narrow"));
        poster_stack.set_visible_child_name("wide");

        let crumb_icon = gtk::Image::from_icon_name("go-previous-symbolic");
        crumb_icon.set_pixel_size(14);
        let breadcrumb_label = gtk::Label::new(None);
        breadcrumb_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let crumb_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        crumb_box.append(&crumb_icon);
        crumb_box.append(&breadcrumb_label);
        let breadcrumb = gtk::Button::new();
        breadcrumb.set_child(Some(&crumb_box));
        breadcrumb.set_has_frame(false);
        breadcrumb.add_css_class("flat");
        breadcrumb.add_css_class("media-breadcrumb");
        breadcrumb.set_halign(gtk::Align::Start);
        breadcrumb.set_cursor_from_name(Some("pointer"));
        breadcrumb.set_visible(false);

        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.add_css_class("title-1");

        let meta_chips = adw::WrapBox::new();
        meta_chips.set_child_spacing(8);
        meta_chips.set_line_spacing(8);
        meta_chips.set_halign(gtk::Align::Start);
        meta_chips.set_visible(false);

        let spinner = gtk::Spinner::new();
        spinner.set_halign(gtk::Align::Start);

        let episodes_title = gtk::Label::new(Some("Episodes"));
        episodes_title.set_xalign(0.0);
        episodes_title.set_hexpand(true);
        episodes_title.add_css_class("title-3");
        episodes_title.add_css_class("heading");
        episodes_title.add_css_class("media-section-title");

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
        {
            let summary_weak = episodes_summary.downgrade();
            let read_summary = episodes.watched_summary_reader();
            episodes.set_on_watch_change(Some(Rc::new(move |_, _| {
                if let (Some(summary), Some((total, watched))) =
                    (summary_weak.upgrade(), read_summary())
                {
                    if total > 0 {
                        summary.set_text(&format!("{watched} of {total} watched"));
                    }
                }
            })));
        }

        let info = gtk::Box::new(gtk::Orientation::Vertical, 10);
        info.set_hexpand(true);
        info.set_valign(gtk::Align::Center);
        info.append(&breadcrumb);
        info.append(&title);
        info.append(&meta_chips);
        info.append(&spinner);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 24);
        header.set_hexpand(true);
        header.append(&poster_stack);
        header.append(&info);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
        body.set_margin_bottom(12);
        body.append(&episodes_header);

        let page = MediaPage::new_with_virtual_list(
            &header,
            &body,
            &episodes.grid,
            PageLayout::Illustrated(poster_stack),
        );
        page.connect_compact({
            let episodes = episodes.clone();
            move |is_compact| episodes.set_compact(is_compact)
        });

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.set_vexpand(true);
        outer.append(&page.widget);

        let series_target: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
        let navigate: Rc<RefCell<Option<Navigate>>> = Rc::new(RefCell::new(None));
        {
            let target = series_target.clone();
            let nav = navigate.clone();
            breadcrumb.connect_clicked(move |_| {
                let target = target.borrow().clone();
                let nav = nav.borrow().clone();
                if let (Some((id, name)), Some(nav)) = (target, nav) {
                    nav(id, name, "Series".to_string());
                }
            });
        }

        Self {
            widget: outer,
            api,
            page,
            poster,
            breadcrumb,
            breadcrumb_label,
            series_target,
            title,
            meta_chips,
            episodes_summary,
            episodes,
            spinner,
            navigate,
            rendered: Default::default(),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        self.episodes.set_open_item(Some(cb.clone()));
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn load(&self, season_id: &str, name: &str) {
        self.load_internal(season_id, name, false);
    }

    pub fn refresh(&self, season_id: &str, name: &str) {
        self.load_internal(season_id, name, true);
    }

    fn load_internal(&self, season_id: &str, name: &str, force_refresh: bool) {
        let load = self.page.begin(&self.api, season_id);
        let same_season = self
            .rendered
            .borrow()
            .as_ref()
            .is_some_and(|(sid, _)| sid == season_id);
        if !force_refresh || !same_season {
            *self.rendered.borrow_mut() = None;
            self.title.set_text(name);
            self.breadcrumb.set_visible(false);
            *self.series_target.borrow_mut() = None;
            for child in crate::ui::children(&self.meta_chips) {
                self.meta_chips.remove(&child);
            }
            self.meta_chips.set_visible(false);
            self.episodes_summary.set_text("");
            self.poster.clear();
            self.episodes.clear();
        }
        self.spinner.start();

        let api = self.api.clone();
        let title = self.title.clone();
        let breadcrumb = self.breadcrumb.clone();
        let breadcrumb_label = self.breadcrumb_label.clone();
        let series_target = self.series_target.clone();
        let meta_chips = self.meta_chips.clone();
        let episodes_summary = self.episodes_summary.clone();
        let poster = self.poster.clone();
        let episodes_list = self.episodes.clone();
        let page = self.page.clone();
        run_season_load(
            &self.api,
            season_id,
            force_refresh,
            self.spinner.clone(),
            self.rendered.clone(),
            move |api| load.is_current(api),
            move |bundle| {
                let (season, series, mut episodes) =
                    (bundle.season, bundle.series, bundle.episodes);
                page.set_item(&api, &series);
                let series_name = series.name.as_deref().unwrap_or_default();
                if let Some(series_id) = series.id.as_deref().filter(|id| !id.is_empty()) {
                    if !series_name.is_empty() {
                        breadcrumb_label.set_text(series_name);
                        breadcrumb.set_visible(true);
                        *series_target.borrow_mut() =
                            Some((series_id.to_string(), series_name.to_string()));
                    }
                }
                let season_name = season
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(series_name);
                title.set_text(season_name);

                if let Some(id) = season
                    .id
                    .as_deref()
                    .filter(|_| season.image_tag("Primary").is_some())
                {
                    poster.load_item_image(&api, id, "Primary", season.image_tag("Primary"), 420);
                } else if let Some(id) = series.id.as_deref() {
                    poster.load_item_image(&api, id, "Primary", series.image_tag("Primary"), 420);
                }

                for child in crate::ui::children(&meta_chips) {
                    meta_chips.remove(&child);
                }
                meta_chips.set_visible(false);
                episodes.sort_by_key(|episode| episode.index_number.unwrap_or(0));
                let watched_count = episodes.iter().filter(|ep| fully_watched(ep)).count();
                let total = episodes.len();
                if total > 0 {
                    meta_chips.append(&meta_chip(&format!(
                        "{total} {}",
                        if total == 1 { "Episode" } else { "Episodes" }
                    )));
                    if let Some(year) = season.production_year.or(series.production_year) {
                        meta_chips.append(&meta_separator());
                        meta_chips.append(&meta_chip(&year.to_string()));
                    }
                    if watched_count == total {
                        meta_chips.append(&meta_separator());
                        meta_chips.append(&meta_chip_accent("Watched"));
                    } else if watched_count > 0 {
                        meta_chips.append(&meta_separator());
                        meta_chips.append(&meta_chip_accent(&format!(
                            "{watched_count} / {total} watched"
                        )));
                    }
                    meta_chips.set_visible(true);
                    episodes_summary.set_text(&format!("{watched_count} of {total} watched"));
                }

                let arcs: Vec<Arc<BaseItemDto>> = episodes.into_iter().map(Arc::new).collect();
                episodes_list.set_episodes(&arcs, fully_watched);
            },
        );
    }
}

#[cfg(test)]
mod thumbnail_tests {
    use super::*;
    use crate::ui::virtual_list::{EpisodeItem, EpisodeRowWidgets};

    #[test]
    #[ignore = "requires a GTK display"]
    fn mixed_artwork_fills_equal_thumbnail_allocations() {
        gtk::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        for style in [EpisodeListStyle::Clean, EpisodeListStyle::Editorial] {
            let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let mut pictures = Vec::new();
            for (width, height) in [(1600, 900), (800, 600)] {
                let cell = EpisodeRowWidgets::new(
                    api.clone(),
                    style,
                    (160, 120),
                    Rc::new(RefCell::new(None)),
                    Rc::new(RefCell::new(None)),
                );
                let item = EpisodeItem::new(Arc::new(BaseItemDto::default()), false);
                cell.bind(&api, &item, (160, 120));
                let (frame, picture) = cell.thumbnail_widgets();
                let bytes = adw::glib::Bytes::from_owned(vec![255u8; width * height * 4]);
                let texture = gtk::gdk::MemoryTexture::new(
                    width as i32,
                    height as i32,
                    gtk::gdk::MemoryFormat::R8g8b8a8,
                    &bytes,
                    width * 4,
                );
                picture.set_paintable(Some(&texture));
                list.append(&cell.root);
                pictures.push((frame, picture));
            }
            let window = gtk::Window::builder()
                .default_width(730)
                .child(&list)
                .build();
            window.present();
            let context = adw::glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while std::time::Instant::now() < deadline {
                while context.pending() {
                    context.iteration(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            for (frame, picture) in pictures {
                assert_eq!((frame.width(), frame.height()), (160, 120));
                assert_eq!((picture.width(), picture.height()), (160, 120));
                assert_eq!(picture.content_fit(), gtk::ContentFit::Cover);
            }
            window.close();
        }
    }
}
