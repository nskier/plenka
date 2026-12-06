use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use adw::prelude::*;
use async_channel::bounded;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::async_image::AsyncImage;
use crate::ui::media::{fully_watched, rounded_image_frame, WatchedIndicator};
use crate::ui::media_page::{MediaPage, PageLayout};
use crate::ui::{card, runtime, Navigate};

struct ThumbnailEntry {
    frame: glib::WeakRef<gtk::Overlay>,
    full_width: i32,
    full_height: i32,
    compact_width: i32,
    compact_height: i32,
}

/// Shared responsive thumbnail tracker attached to a single `adw::BreakpointBin`
/// rather than allocating a `BreakpointBin` per episode row.
#[derive(Clone)]
pub(super) struct CompactThumbnails {
    compact: Rc<Cell<bool>>,
    entries: Rc<RefCell<Vec<ThumbnailEntry>>>,
}

impl CompactThumbnails {
    pub(super) fn new(bin: &adw::BreakpointBin) -> Self {
        let compact = Rc::new(Cell::new(false));
        let entries = Rc::new(RefCell::new(Vec::new()));
        let tracker = Self { compact, entries };

        let breakpoint =
            adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 460px").unwrap());
        {
            let tracker = tracker.clone();
            breakpoint.connect_apply(move |_| tracker.set_compact(true));
        }
        {
            let tracker = tracker.clone();
            breakpoint.connect_unapply(move |_| tracker.set_compact(false));
        }
        bin.add_breakpoint(breakpoint);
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
        let compact_width = 80;
        let compact_height = (80.0 / aspect_ratio).round() as i32;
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
    title: gtk::Label,
    subtitle: gtk::Label,
    episodes: gtk::ListBox,
    spinner: gtk::Spinner,
    navigate: RefCell<Option<Navigate>>,
}

impl SeasonView {
    pub fn new(api: Api) -> Self {
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_wrap(true);
        title.add_css_class("title-1");
        let subtitle = gtk::Label::new(None);
        subtitle.set_xalign(0.0);
        subtitle.set_wrap(true);
        subtitle.add_css_class("title-3");
        let spinner = gtk::Spinner::new();
        spinner.set_halign(gtk::Align::Start);
        let episodes_title = gtk::Label::new(Some("Episodes"));
        episodes_title.set_xalign(0.0);
        episodes_title.add_css_class("title-2");
        episodes_title.add_css_class("heading");
        let episodes = gtk::ListBox::new();
        episodes.set_selection_mode(gtk::SelectionMode::None);
        episodes.add_css_class("boxed-list");
        episodes.set_halign(gtk::Align::Fill);

        let info = gtk::Box::new(gtk::Orientation::Vertical, 8);
        info.set_hexpand(true);
        info.set_valign(gtk::Align::Start);
        info.append(&title);
        info.append(&subtitle);
        info.append(&spinner);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
        body.append(&episodes_title);
        body.append(&episodes);
        let page = MediaPage::new(&info, &body, PageLayout::Text);
        let compact_thumbs = CompactThumbnails::new(&page.widget);

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.set_vexpand(true);
        outer.append(&page.widget);

        Self {
            widget: outer,
            api,
            page,
            compact_thumbs,
            title,
            subtitle,
            episodes,
            spinner,
            navigate: RefCell::new(None),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn load(&self, season_id: &str, name: &str) {
        let load = self.page.begin(&self.api, season_id);
        self.title.set_text(name);
        self.subtitle.set_text("");
        self.spinner.start();
        self.compact_thumbs.clear();
        clear_list(&self.episodes);

        let api = self.api.clone();
        let season_id = season_id.to_string();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = async {
                let season = api.item(&season_id, crate::api::FIELD_DETAIL).await?;
                let series_id = season
                    .series_id
                    .clone()
                    .or_else(|| season.parent_id.clone())
                    .ok_or_else(|| anyhow::anyhow!("season is missing its series ID"))?;
                let (series, episodes) = tokio::try_join!(
                    api.item(&series_id, crate::api::FIELD_DETAIL),
                    api.episodes(&series_id, Some(&season_id)),
                )?;
                Ok::<_, anyhow::Error>((season, series, episodes))
            }
            .await;
            let _ = tx.send(result).await;
        });

        let api = self.api.clone();
        let title = self.title.clone();
        let subtitle = self.subtitle.clone();
        let episodes_list = self.episodes.clone();
        let spinner = self.spinner.clone();
        let navigate = self.navigate.borrow().clone();
        let page = self.page.clone();
        let compact_thumbs = self.compact_thumbs.clone();
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else {
                return;
            };
            if !load.is_current(&api) {
                return;
            }
            spinner.stop();
            let Ok((season, series, mut episodes)) = result else {
                return;
            };
            title.set_text(series.name.as_deref().unwrap_or_default());
            page.set_item(&api, &series);
            subtitle.set_text(season.name.as_deref().unwrap_or_default());
            episodes.sort_by_key(|episode| episode.index_number.unwrap_or(0));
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
        });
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

    let title = gtk::Label::new(Some(&format!(
        "{}  ·  {}",
        card::episode_label(episode),
        episode.name.as_deref().unwrap_or("Episode")
    )));
    title.set_xalign(0.0);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_max_width_chars(1);
    title.add_css_class("heading");
    let detail = gtk::Label::new(Some(&episode_detail(episode)));
    detail.set_xalign(0.0);
    detail.add_css_class("dim-label");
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
    overview.set_lines(3);
    overview.set_max_width_chars(1);
    overview.add_css_class("dim-label");
    overview.add_css_class("series-episode-overview");

    let text = gtk::Box::new(gtk::Orientation::Vertical, 6);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    text.append(&title);
    text.append(&detail);
    text.append(&overview);
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    content.append(&image_frame);
    content.append(&text);

    let button = gtk::Button::new();
    button.set_child(Some(&content));
    button.set_has_frame(false);
    button.add_css_class("flat");
    button.set_hexpand(true);
    button.set_halign(gtk::Align::Fill);
    if let Some(nav) = navigate {
        let item_id = episode.id.clone().unwrap_or_default();
        let item_name = episode.name.clone().unwrap_or_default();
        button.connect_clicked(move |_| {
            nav(item_id.clone(), item_name.clone(), "Episode".into());
        });
    }

    let watched = gtk::Button::new();
    watched.add_css_class("circular");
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
    let id = episode.id.clone().unwrap_or_default();
    image.load_item_image(api, &id, "Primary", episode.image_tag("Primary"), 240);
    row
}

pub(super) fn episode_image_width(episodes: &[BaseItemDto]) -> i32 {
    const IMAGE_HEIGHT: i32 = 120;
    (IMAGE_HEIGHT as f64 * episode_image_aspect_ratio(episodes) as f64).round() as i32
}

pub(super) fn episode_image_aspect_ratio(episodes: &[BaseItemDto]) -> f32 {
    episodes
        .iter()
        .filter_map(|episode| episode.primary_image_aspect_ratio)
        .filter(|ratio| *ratio > 0.0)
        .min_by(|left, right| left.total_cmp(right))
        .unwrap_or(4.0 / 3.0) as f32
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
