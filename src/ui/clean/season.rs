use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;

use super::media_page::{
    meta_chip, meta_chip_accent, meta_separator, ArtworkFrame, MediaPage, PageLayout,
};
use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::async_image::AsyncImage;
use crate::ui::media::{fully_watched, rounded_image_frame, WatchedIndicator};
use crate::ui::season::{RenderedSeason, SeasonBundle};
use crate::ui::{card, Navigate};

struct ThumbnailEntry {
    frame: glib::WeakRef<gtk::Overlay>,
    full_width: i32,
    full_height: i32,
    compact_width: i32,
    compact_height: i32,
}

/// Shared responsive thumbnail tracker hooked into `MediaPage`'s compact
/// breakpoint so it never clashes with page breakpoints or allocates a
/// `BreakpointBin` per episode row.
#[derive(Clone)]
pub(super) struct CompactThumbnails {
    compact: Rc<Cell<bool>>,
    entries: Rc<RefCell<Vec<ThumbnailEntry>>>,
}

impl CompactThumbnails {
    pub(super) fn new(page: &MediaPage) -> Self {
        let compact = Rc::new(Cell::new(false));
        let entries = Rc::new(RefCell::new(Vec::new()));
        let tracker = Self { compact, entries };

        let tracker_cb = tracker.clone();
        page.connect_compact(move |is_compact| tracker_cb.set_compact(is_compact));
        tracker
    }

    fn set_compact(&self, is_compact: bool) {
        self.compact.set(is_compact);
        let mut entries = self.entries.borrow_mut();
        entries.retain(|entry| {
            let Some(frame) = entry.frame.upgrade() else {
                return false;
            };
            let (width, height) = if is_compact {
                (entry.compact_width, entry.compact_height)
            } else {
                (entry.full_width, entry.full_height)
            };
            frame.set_size_request(width, height);
            true
        });
    }

    pub(super) fn clear(&self) {
        self.entries.borrow_mut().clear();
    }

    fn register(&self, frame: &gtk::Overlay, full_width: i32, full_height: i32, aspect_ratio: f32) {
        let compact_width = 112;
        let compact_height = (112.0 / aspect_ratio).round() as i32;
        if self.compact.get() {
            frame.set_size_request(compact_width, compact_height);
        }
        let mut entries = self.entries.borrow_mut();
        entries.retain(|entry| entry.frame.upgrade().is_some());
        entries.push(ThumbnailEntry {
            frame: frame.downgrade(),
            full_width,
            full_height,
            compact_width,
            compact_height,
        });
    }
}

pub struct SeasonView {
    pub widget: gtk::Box,
    api: Api,
    page: MediaPage,
    compact_thumbs: CompactThumbnails,
    poster: AsyncImage,
    breadcrumb: gtk::Button,
    breadcrumb_label: gtk::Label,
    series_target: Rc<RefCell<Option<(String, String)>>>,
    title: gtk::Label,
    meta_chips: adw::WrapBox,
    episodes_summary: gtk::Label,
    episodes: gtk::ListBox,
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

        let episodes = gtk::ListBox::new();
        episodes.set_selection_mode(gtk::SelectionMode::None);
        episodes.add_css_class("episode-list");
        episodes.set_halign(gtk::Align::Fill);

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
        body.append(&episodes_header);
        body.append(&episodes);

        let page = MediaPage::new(&header, &body, PageLayout::Illustrated(poster_stack));
        let compact_thumbs = CompactThumbnails::new(&page);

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
            compact_thumbs,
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
            rendered: Rc::new(RefCell::new(None)),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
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
            self.compact_thumbs.clear();
            clear_list(&self.episodes);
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
        let navigate = self.navigate.borrow().clone();
        let page = self.page.clone();
        let compact_thumbs = self.compact_thumbs.clone();
        let render = move |SeasonBundle {
                               season,
                               series,
                               episodes,
                           }: SeasonBundle| {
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

            if let (Some(id), Some(tag)) = (
                season.id.as_deref().filter(|id| !id.is_empty()),
                season.image_tag("Primary"),
            ) {
                poster.load_item_image(&api, id, "Primary", Some(tag), 420);
            } else if let (Some(id), Some(tag)) = (
                series.id.as_deref().filter(|id| !id.is_empty()),
                series.image_tag("Primary"),
            ) {
                poster.load_item_image(&api, id, "Primary", Some(tag), 420);
            } else {
                poster.clear();
            }

            for child in crate::ui::children(&meta_chips) {
                meta_chips.remove(&child);
            }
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
            } else {
                meta_chips.set_visible(false);
                episodes_summary.set_text("");
            }

            compact_thumbs.clear();
            clear_list(&episodes_list);
            let image_width = episode_image_width(&episodes);
            let image_aspect_ratio = episode_image_aspect_ratio(&episodes);
            for episode in episodes {
                let row = episode_row(
                    &api,
                    &episode,
                    navigate.clone(),
                    EpisodeRowMedia {
                        image_width,
                        image_aspect_ratio,
                        compact_thumbs: Some(&compact_thumbs),
                        on_watch_change: None,
                        indicator: None,
                    },
                );
                episodes_list.append(&row);
            }
        };
        crate::ui::season::run_season_load(
            &self.api,
            season_id,
            force_refresh,
            self.spinner.clone(),
            self.rendered.clone(),
            move |api| load.is_current(api),
            render,
        );
    }
}

pub(super) struct EpisodeRowMedia<'a> {
    pub image_width: i32,
    pub image_aspect_ratio: f32,
    pub compact_thumbs: Option<&'a CompactThumbnails>,
    pub on_watch_change: Option<Rc<dyn Fn(String, bool)>>,
    pub indicator: Option<WatchedIndicator>,
}

pub(super) fn episode_row(
    api: &Api,
    episode: &BaseItemDto,
    navigate: Option<Navigate>,
    media: EpisodeRowMedia<'_>,
) -> gtk::ListBoxRow {
    let image = AsyncImage::new();
    image.picture.set_content_fit(gtk::ContentFit::Cover);
    image.picture.set_can_shrink(true);
    image.picture.set_halign(gtk::Align::Fill);
    image.picture.set_valign(gtk::Align::Fill);
    image.picture.set_hexpand(false);
    image.picture.set_vexpand(false);
    let image_height = (media.image_width as f32 / media.image_aspect_ratio).round() as i32;
    let image_frame = rounded_image_frame(&image.picture, media.image_width, image_height);
    image_frame.set_hexpand(false);
    image_frame.set_vexpand(false);
    if let Some(compact_thumbs) = media.compact_thumbs {
        compact_thumbs.register(
            &image_frame,
            media.image_width,
            image_height,
            media.image_aspect_ratio,
        );
    }
    let indicator = media
        .indicator
        .unwrap_or_else(|| WatchedIndicator::new(fully_watched(episode)));
    image_frame.add_overlay(&indicator.widget);
    image_frame.set_measure_overlay(&indicator.widget, false);

    if !fully_watched(episode) {
        if let Some(pct) = episode
            .user_data
            .as_ref()
            .and_then(|u| u.played_percentage)
            .filter(|pct| *pct > 0.0)
        {
            let progress = gtk::ProgressBar::new();
            progress.set_fraction((pct / 100.0).clamp(0.0, 1.0));
            progress.set_show_text(false);
            progress.set_hexpand(true);
            progress.set_vexpand(false);
            progress.set_halign(gtk::Align::Fill);
            progress.set_valign(gtk::Align::End);
            progress.set_margin_bottom(0);
            progress.set_can_target(false);
            progress.add_css_class("media-card-progress");
            image_frame.add_overlay(&progress);
            image_frame.set_measure_overlay(&progress, false);
            image_frame.set_clip_overlay(&progress, true);
        }
    }

    let kicker_text = episode
        .index_number
        .map(|n| format!("EPISODE {n}"))
        .unwrap_or_else(|| card::episode_label(episode));
    let kicker = gtk::Label::new(Some(&kicker_text));
    kicker.set_xalign(0.0);
    kicker.add_css_class("episode-row-kicker");
    kicker.add_css_class("numeric");

    let detail_text = episode_detail(episode);
    let meta_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    if !kicker_text.is_empty() {
        meta_row.append(&kicker);
    }
    if !detail_text.is_empty() {
        let sep = gtk::Label::new(Some("·"));
        sep.add_css_class("dim-label");
        let detail = gtk::Label::new(Some(&detail_text));
        detail.set_xalign(0.0);
        detail.add_css_class("dim-label");
        detail.add_css_class("numeric");
        if !kicker_text.is_empty() {
            meta_row.append(&sep);
        }
        meta_row.append(&detail);
    }

    let title = gtk::Label::new(Some(episode.name.as_deref().unwrap_or("Episode")));
    title.set_xalign(0.0);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_max_width_chars(1);
    title.add_css_class("episode-row-title");

    let overview_text = episode
        .overview
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let overview = gtk::Label::new(Some(&overview_text));
    overview.set_xalign(0.0);
    overview.set_wrap(true);
    overview.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    overview.set_ellipsize(gtk::pango::EllipsizeMode::End);
    overview.set_lines(2);
    overview.set_max_width_chars(1);
    overview.add_css_class("dim-label");
    overview.add_css_class("series-episode-overview");
    overview.set_visible(!overview_text.is_empty());

    let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    text.append(&meta_row);
    text.append(&title);
    text.append(&overview);
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    content.append(&image_frame);
    content.append(&text);

    let button = gtk::Button::new();
    button.set_child(Some(&content));
    button.set_has_frame(false);
    button.add_css_class("flat");
    button.add_css_class("episode-row-button");
    button.set_hexpand(true);
    button.set_halign(gtk::Align::Fill);
    button.set_cursor_from_name(Some("pointer"));
    if let Some(nav) = navigate {
        let item_id = episode.id.clone().unwrap_or_default();
        let item_name = episode.name.clone().unwrap_or_default();
        button.connect_clicked(move |_| {
            nav(item_id.clone(), item_name.clone(), "Episode".into());
        });
    }

    let watched = gtk::Button::new();
    watched.add_css_class("circular");
    watched.add_css_class("flat");
    watched.add_css_class("episode-row-watched");
    watched.set_margin_end(10);
    watched.set_valign(gtk::Align::Center);
    let indicator_widget = indicator.widget.clone();
    let on_watch_change = media.on_watch_change;
    let watch_change = {
        let id = episode.id.clone().unwrap_or_default();
        Rc::new(move |watched| {
            indicator.set_watched(watched);
            if let Some(on_change) = &on_watch_change {
                on_change(id.clone(), watched);
            }
        }) as Rc<dyn Fn(bool)>
    };
    let (state, _) = super::series::configure_watched_button_with_change(
        &watched,
        api,
        episode,
        Some(watch_change),
    );
    let watched_button = watched.clone();
    indicator_widget.connect_visible_notify(move |indicator| {
        state.set(indicator.is_visible());
        super::series::set_watched_icon(&watched_button, state.get());
    });
    let row_content = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    row_content.append(&button);
    row_content.append(&watched);

    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_child(Some(&row_content));
    if let (Some(id), Some(tag)) = (
        episode.id.as_deref().filter(|id| !id.is_empty()),
        episode.image_tag("Primary"),
    ) {
        image.load_item_image(api, id, "Primary", Some(tag), 360);
    }
    row
}

pub(super) fn episode_image_width(episodes: &[BaseItemDto]) -> i32 {
    const IMAGE_HEIGHT: i32 = 112;
    (IMAGE_HEIGHT as f64 * episode_image_aspect_ratio(episodes) as f64).round() as i32
}

pub(super) fn episode_image_aspect_ratio(episodes: &[BaseItemDto]) -> f32 {
    episodes
        .iter()
        .filter_map(|episode| episode.primary_image_aspect_ratio)
        .filter(|ratio| *ratio > 0.0)
        .min_by(|left, right| left.total_cmp(right))
        .unwrap_or(16.0 / 9.0) as f32
}

fn episode_detail(episode: &BaseItemDto) -> String {
    let mut parts = Vec::new();
    if let Some(duration) = episode.run_time_ticks {
        parts.push(crate::ui::format_duration(Some(duration)));
    }
    if let Some(rating) = episode.community_rating {
        parts.push(format!("★ {rating:.1}"));
    }
    parts.join("  ·  ")
}

fn clear_list(list: &gtk::ListBox) {
    for child in crate::ui::children(list) {
        list.remove(&child);
    }
}

#[cfg(test)]
mod thumbnail_tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn mixed_artwork_fills_equal_thumbnail_allocations() {
        gtk::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let list = gtk::ListBox::new();
        let mut pictures = Vec::new();
        for (width, height) in [(1600, 900), (800, 600)] {
            let row = episode_row(
                &api,
                &BaseItemDto::default(),
                None,
                EpisodeRowMedia {
                    image_width: 160,
                    image_aspect_ratio: 4.0 / 3.0,
                    compact_thumbs: None,
                    on_watch_change: None,
                    indicator: None,
                },
            );
            assert!(!row.is_activatable());
            let row_content = row.child().unwrap().downcast::<gtk::Box>().unwrap();
            let button = row_content
                .first_child()
                .unwrap()
                .downcast::<gtk::Button>()
                .unwrap();
            let content = button.child().unwrap();
            let frame = content.first_child().unwrap();
            let picture = crate::ui::children(&frame)
                .into_iter()
                .find_map(|child| child.downcast::<gtk::Picture>().ok())
                .unwrap();
            let bytes = adw::glib::Bytes::from_owned(vec![255u8; width * height * 4]);
            let texture = gtk::gdk::MemoryTexture::new(
                width as i32,
                height as i32,
                gtk::gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                width * 4,
            );
            picture.set_paintable(Some(&texture));
            list.append(&row);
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
