use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[cfg(test)]
use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::async_image::AsyncImage;
use crate::ui::media::{fully_watched, rounded_image_frame, WatchedIndicator};
use crate::ui::style;
use crate::ui::{Navigate, Play};

pub const CARD_WIDTH: i32 = 180;

thread_local! {
    static EDITORIAL_CARDS: Cell<bool> = const { Cell::new(false) };
}

pub fn set_editorial_mode(enabled: bool) {
    EDITORIAL_CARDS.with(|cell| cell.set(enabled));
}

fn card_text_xalign() -> f32 {
    if EDITORIAL_CARDS.with(Cell::get) {
        0.0
    } else {
        0.5
    }
}

pub struct MediaCard {
    pub widget: gtk::Box,
    pub watched: WatchedIndicator,
}

#[derive(Clone, Copy)]
pub enum CardAspect {
    Portrait,
    Landscape,
}

#[derive(Clone, Copy)]
pub enum CardImageSource {
    Primary,
    Landscape { use_episode_images: bool },
}

pub struct CardOptions<'a> {
    pub api: &'a Api,
    pub item: &'a BaseItemDto,
    pub aspect: CardAspect,
    pub width: i32,
    pub title: &'a str,
    pub subtitle: &'a str,
    pub show_progress: bool,
    pub navigate: Option<Navigate>,
    pub play: Option<Play>,
    pub image_source: CardImageSource,
}

/// Title + optional progress used to build a media card button.
pub fn subtitle_for(item: &BaseItemDto) -> String {
    match item.item_type() {
        "Series" | "Movie" => item
            .production_year
            .map(|year| year.to_string())
            .unwrap_or_default(),
        "Season" => item.name.clone().unwrap_or_default(),
        _ => String::new(),
    }
}

pub fn format_playback_seconds(secs: f64) -> String {
    let total = secs as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn episode_label(item: &BaseItemDto) -> String {
    let eps = item
        .parent_index_number
        .map(|s| format!("S{s}"))
        .unwrap_or_default();
    let num = item
        .index_number
        .map(|e| format!("E{e:02}"))
        .unwrap_or_default();
    format!("{eps}{num}")
}

/// A portrait media card: thumbnail image over a title, with an optional
/// progress bar beneath.
pub fn build(
    api: &Api,
    item: &BaseItemDto,
    width: i32,
    show_progress: bool,
    navigate: Option<Navigate>,
    play: Option<Play>,
) -> gtk::Box {
    let title = item.name.as_deref().unwrap_or("");
    let subtitle = subtitle_for(item);
    build_card(CardOptions {
        api,
        item,
        aspect: CardAspect::Portrait,
        width,
        title,
        subtitle: &subtitle,
        show_progress,
        navigate,
        play,
        image_source: CardImageSource::Primary,
    })
    .widget
}

/// A landscape home card: 16:9 rounded thumbnail with an optional progress
/// bar overlapping its bottom edge, plus centered title and subtitle lines.
#[allow(clippy::too_many_arguments)]
pub fn build_landscape(
    api: &Api,
    item: &BaseItemDto,
    title_text: &str,
    subtitle_text: &str,
    width: i32,
    show_progress: bool,
    navigate: Option<Navigate>,
    play: Option<Play>,
) -> MediaCard {
    build_card(CardOptions {
        api,
        item,
        aspect: CardAspect::Landscape,
        width,
        title: title_text,
        subtitle: subtitle_text,
        show_progress,
        navigate,
        play,
        image_source: CardImageSource::Landscape {
            use_episode_images: true,
        },
    })
}

struct CardShell {
    root: gtk::Box,
    frame: gtk::Overlay,
    image: AsyncImage,
    hover_shade: gtk::Box,
    play_button: gtk::Button,
    watched: WatchedIndicator,
    title: gtk::Label,
    title_button: gtk::Button,
    subtitle: gtk::Label,
}

impl CardShell {
    fn new(width: i32, height: i32, box_spacing: i32) -> Self {
        style::ensure_registered();

        let image = AsyncImage::new();
        let p = &image.picture;
        p.set_content_fit(gtk::ContentFit::Cover);
        p.set_halign(gtk::Align::Fill);
        p.set_valign(gtk::Align::Fill);
        p.set_hexpand(false);
        p.add_css_class("media-card-image");

        let frame = rounded_image_frame(p, width, height);
        frame.add_css_class("media-card-frame");
        frame.set_overflow(gtk::Overflow::Hidden);
        frame.set_size_request(width, height);
        frame.set_halign(gtk::Align::Start);
        frame.set_hexpand(false);

        let hover_shade = gtk::Box::new(gtk::Orientation::Vertical, 0);
        hover_shade.add_css_class("media-card-hover-shade");
        hover_shade.set_hexpand(true);
        hover_shade.set_vexpand(true);
        hover_shade.set_can_target(false);
        hover_shade.set_visible(false);
        frame.add_overlay(&hover_shade);

        let play_button = gtk::Button::from_icon_name("media-playback-start-symbolic");
        play_button.add_css_class("media-card-play");
        play_button.add_css_class("circular");
        play_button.set_halign(gtk::Align::Center);
        play_button.set_valign(gtk::Align::Center);
        play_button.set_tooltip_text(Some("Play"));
        play_button.set_visible(false);
        frame.add_overlay(&play_button);

        let watched = WatchedIndicator::add_to(&frame, false);
        let xalign = card_text_xalign();
        let make_label = |extra: &[&str]| {
            let l = gtk::Label::new(None);
            l.set_xalign(xalign);
            l.set_width_chars(1);
            l.set_max_width_chars(1);
            l.set_lines(1);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_hexpand(true);
            l.set_halign(gtk::Align::Fill);
            for cls in extra {
                l.add_css_class(cls);
            }
            l
        };
        let title = make_label(&[]);
        let title_button = gtk::Button::new();
        title_button.set_has_frame(false);
        title_button.add_css_class("flat");
        title_button.add_css_class("media-card-title");
        title_button.set_size_request(width, -1);
        title_button.set_hexpand(true);
        title_button.set_halign(gtk::Align::Fill);
        title_button.set_child(Some(&title));
        let subtitle = make_label(&["dim-label", "media-card-subtitle"]);
        subtitle.set_visible(false);

        let root = gtk::Box::new(gtk::Orientation::Vertical, box_spacing);
        root.set_size_request(width, -1);
        root.set_halign(gtk::Align::Start);
        root.set_valign(gtk::Align::Start);
        root.set_hexpand(false);
        root.append(&frame);
        root.append(&title_button);
        root.append(&subtitle);

        Self {
            root,
            frame,
            image,
            hover_shade,
            play_button,
            watched,
            title,
            title_button,
            subtitle,
        }
    }

    fn connect_actions(&self, on_play: impl Fn() + Clone + 'static, on_nav: impl Fn() + 'static) {
        let play_btn_cb = on_play.clone();
        self.play_button.connect_clicked(move |_| play_btn_cb());
        self.title_button.connect_clicked(move |_| on_nav());

        let click = gtk::GestureClick::new();
        click.set_button(gtk::gdk::BUTTON_PRIMARY);
        let (frame_w, play_w) = (self.frame.downgrade(), self.play_button.downgrade());
        click.connect_released(move |gesture, _, x, y| {
            if let (Some(frame), Some(btn)) = (frame_w.upgrade(), play_w.upgrade()) {
                if frame
                    .pick(x, y, gtk::PickFlags::DEFAULT)
                    .is_some_and(|t| t == btn || t.is_ancestor(&btn))
                {
                    return;
                }
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            on_play();
        });
        self.frame.add_controller(click);
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_content(
        &self,
        api: &Api,
        item: &BaseItemDto,
        width: i32,
        title: &str,
        title_tooltip: Option<&str>,
        subtitle: &str,
        has_navigate: bool,
        has_play: bool,
        image_source: CardImageSource,
    ) {
        let xalign = card_text_xalign();
        self.title.set_xalign(xalign);
        self.title.set_text(title);
        self.title_button.set_tooltip_text(title_tooltip);
        self.title_button
            .set_cursor_from_name(has_navigate.then_some("pointer"));

        self.subtitle.set_xalign(xalign);
        self.subtitle.set_text(subtitle);
        self.subtitle.set_visible(!subtitle.is_empty());

        self.hover_shade.set_visible(has_play);
        self.play_button.set_visible(has_play);
        style::set_css_class(&self.frame, "media-card-image-button", has_play);
        self.frame
            .set_cursor_from_name(has_play.then_some("pointer"));
        self.watched.set_watched(fully_watched(item));

        if let Some((image_id, kind, tag)) = resolve_image_target(item, image_source) {
            let max_width = card_image_max_width(width, &self.image.picture);
            self.image
                .load_item_image(api, &image_id, kind, Some(tag), max_width);
        } else {
            self.image.clear();
        }
    }
}

pub fn build_card(options: CardOptions<'_>) -> MediaCard {
    let (height, box_spacing, title_tooltip) = match options.aspect {
        CardAspect::Portrait => (options.width * 3 / 2, 5, options.item.name.as_deref()),
        CardAspect::Landscape => ((options.width as f32 * 9.0 / 16.0) as i32, 4, None),
    };
    let shell = CardShell::new(options.width, height, box_spacing);
    if let Some(pct) = options
        .show_progress
        .then(|| options.item.user_data.as_ref()?.played_percentage)
        .flatten()
        .map(|pct| pct.clamp(0.0, 100.0))
    {
        add_progress_overlay(&shell.frame, pct);
    }

    let (has_nav, has_play) = (options.navigate.is_some(), options.play.is_some());
    if has_nav || has_play {
        let play_item = options.item.clone();
        let nav_target = (
            options.item.id.clone().unwrap_or_default(),
            options.item.name.clone().unwrap_or_default(),
            options.item.item_type().to_string(),
        );
        shell.connect_actions(
            move || {
                if let Some(cb) = &options.play {
                    cb(play_item.clone());
                }
            },
            move || {
                if let Some(cb) = &options.navigate {
                    cb(
                        nav_target.0.clone(),
                        nav_target.1.clone(),
                        nav_target.2.clone(),
                    );
                }
            },
        );
    }
    shell.bind_content(
        options.api,
        options.item,
        options.width,
        options.title,
        title_tooltip,
        options.subtitle,
        has_nav,
        has_play,
        options.image_source,
    );
    MediaCard {
        widget: shell.root,
        watched: shell.watched,
    }
}

fn card_image_max_width(width: i32, widget: &impl IsA<gtk::Widget>) -> u32 {
    let scale = widget
        .native()
        .and_then(|n| n.surface())
        .or_else(|| {
            let wins = gtk::Window::toplevels();
            let mut first = None;
            for i in 0..wins.n_items() {
                if let Some(w) = wins.item(i).and_then(|o| o.downcast::<gtk::Window>().ok()) {
                    if let Some(s) = w.surface() {
                        if w.is_active() {
                            return Some(s);
                        }
                        first.get_or_insert(s);
                    }
                }
            }
            first
        })
        .map(|s| s.scale())
        .unwrap_or(1.0);
    card_image_max_width_for_scale(width, scale)
}

fn card_image_max_width_for_scale(width: i32, scale: f64) -> u32 {
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 2.0)
    } else {
        1.0
    };
    (width.max(1) as f64 * scale).ceil() as u32
}

/// Resolve an image target only when a verified non-empty tag exists so cards
/// never trigger guaranteed HTTP 404 storms.
fn resolve_image_target(
    item: &BaseItemDto,
    source: CardImageSource,
) -> Option<(String, &'static str, String)> {
    fn non_empty(v: &Option<String>) -> Option<&str> {
        v.as_deref().filter(|s| !s.is_empty())
    }
    let own = |prefer_thumb: bool| -> Option<(String, &'static str, String)> {
        let id = non_empty(&item.id)?;
        let kinds = if prefer_thumb {
            ["Thumb", "Primary"]
        } else {
            ["Primary", "Thumb"]
        };
        for kind in kinds {
            if let Some(tag) = item.image_tag(kind) {
                return Some((id.to_string(), kind, tag));
            }
        }
        item.backdrop_tag()
            .map(|tag| (id.to_string(), "Backdrop", tag))
    };
    let parent_thumb = || {
        let tag = non_empty(&item.parent_thumb_image_tag)?;
        let id = non_empty(&item.parent_thumb_item_id).or_else(|| non_empty(&item.series_id))?;
        Some((id.to_string(), "Thumb", tag.to_string()))
    };
    let series_primary = || {
        Some((
            non_empty(&item.series_id)?.to_string(),
            "Primary",
            non_empty(&item.series_primary_image_tag)?.to_string(),
        ))
    };
    let parent_backdrop = || {
        let (id, tag) = item.backdrop_source()?;
        Some((id, "Backdrop", tag))
    };

    match source {
        CardImageSource::Primary => own(false).or_else(series_primary),
        CardImageSource::Landscape {
            use_episode_images: false,
        } => parent_thumb()
            .or_else(series_primary)
            .or_else(|| own(true))
            .or_else(parent_backdrop),
        CardImageSource::Landscape {
            use_episode_images: true,
        } => own(true)
            .or_else(parent_thumb)
            .or_else(parent_backdrop)
            .or_else(series_primary),
    }
}

fn add_progress_overlay(frame: &gtk::Overlay, pct: f64) {
    if pct <= 0.0 {
        return;
    }
    let progress = gtk::ProgressBar::new();
    progress.set_fraction(pct / 100.0);
    progress.set_show_text(false);
    progress.set_halign(gtk::Align::Fill);
    progress.set_valign(gtk::Align::End);
    progress.set_hexpand(true);
    progress.set_vexpand(false);
    progress.set_margin_bottom(0);
    progress.set_can_target(false);
    progress.add_css_class("media-card-progress");
    frame.add_overlay(&progress);
    frame.set_measure_overlay(&progress, false);
    frame.set_clip_overlay(&progress, true);
}

/// Recyclable portrait card cell for virtualized `gtk::GridView` grids.
pub(crate) struct PortraitCardCell {
    shell: CardShell,
    bound: Rc<RefCell<Option<BaseItemDto>>>,
}

impl PortraitCardCell {
    pub(crate) fn new(
        width: i32,
        editorial: bool,
        navigate: Rc<RefCell<Option<Navigate>>>,
        play: Rc<RefCell<Option<Play>>>,
    ) -> Self {
        let shell = CardShell::new(width, width * 3 / 2, 5);
        shell.root.set_halign(if editorial {
            gtk::Align::Start
        } else {
            gtk::Align::Center
        });
        let bound: Rc<RefCell<Option<BaseItemDto>>> = Default::default();
        let (play_b, nav_b) = (bound.clone(), bound.clone());
        shell.connect_actions(
            move || {
                if let (Some(cb), Some(item)) = (play.borrow().clone(), play_b.borrow().clone()) {
                    cb(item);
                }
            },
            move || {
                if let (Some(cb), Some(item)) = (navigate.borrow().clone(), nav_b.borrow().clone())
                {
                    let id = item.id.clone().unwrap_or_default();
                    let name = item.name.clone().unwrap_or_default();
                    let kind = item.item_type().to_string();
                    cb(id, name, kind);
                }
            },
        );
        Self { shell, bound }
    }

    pub(crate) fn widget(&self) -> &gtk::Box {
        &self.shell.root
    }

    pub(crate) fn bind(
        &self,
        api: &Api,
        item: &BaseItemDto,
        width: i32,
        has_navigate: bool,
        has_play: bool,
    ) {
        let name = item.name.clone().unwrap_or_default();
        *self.bound.borrow_mut() = Some(item.clone());
        self.shell.image.clear();
        self.shell.bind_content(
            api,
            item,
            width,
            &name,
            item.name.as_deref(),
            &subtitle_for(item),
            has_navigate,
            has_play,
            CardImageSource::Primary,
        );
    }

    pub(crate) fn unbind(&self) {
        *self.bound.borrow_mut() = None;
        self.shell.image.clear();
        self.shell.title_button.set_tooltip_text(None);
        self.shell.watched.set_watched(false);
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn subtitle_and_episode_labels_handle_metadata_variants() {
        let movie = BaseItemDto {
            type_field: Some("Movie".into()),
            production_year: Some(2024),
            ..Default::default()
        };
        assert_eq!(subtitle_for(&movie), "2024");

        let series_no_year = BaseItemDto {
            type_field: Some("Series".into()),
            ..Default::default()
        };
        assert_eq!(subtitle_for(&series_no_year), "");

        let season = BaseItemDto {
            type_field: Some("Season".into()),
            name: Some("Season 3".into()),
            ..Default::default()
        };
        assert_eq!(subtitle_for(&season), "Season 3");

        let episode = BaseItemDto {
            type_field: Some("Episode".into()),
            parent_index_number: Some(2),
            index_number: Some(5),
            ..Default::default()
        };
        assert_eq!(episode_label(&episode), "S2E05");
        assert_eq!(format_playback_seconds(65.0), "1:05");
        assert_eq!(format_playback_seconds(3661.0), "1:01:01");
    }

    #[test]
    fn card_scaling_and_artwork_targets_avoid_oversizing_and_404s() {
        use std::collections::HashMap;
        let landscape_show = CardImageSource::Landscape {
            use_episode_images: false,
        };
        let landscape_ep = CardImageSource::Landscape {
            use_episode_images: true,
        };

        assert_eq!(card_image_max_width_for_scale(180, 1.0), 180);
        assert_eq!(card_image_max_width_for_scale(360, 1.5), 540);
        assert_eq!(card_image_max_width_for_scale(180, 3.0), 360);
        assert_eq!(card_image_max_width_for_scale(180, f64::NAN), 180);

        let mut ep = BaseItemDto {
            id: Some("ep-1".into()),
            series_id: Some("s-1".into()),
            parent_thumb_item_id: Some("s-1".into()),
            parent_thumb_image_tag: Some("t-1".into()),
            series_primary_image_tag: Some("sp-1".into()),
            image_tags: Some(HashMap::from([("Primary".into(), "ep-p".into())])),
            ..Default::default()
        };
        assert_eq!(
            resolve_image_target(&ep, landscape_show),
            Some(("s-1".into(), "Thumb", "t-1".into()))
        );
        assert_eq!(
            resolve_image_target(&ep, landscape_ep),
            Some(("ep-1".into(), "Primary", "ep-p".into()))
        );

        // Missing series thumb falls back to SeriesPrimary, then episode Primary (zero 404s).
        ep.parent_thumb_image_tag = None;
        assert_eq!(
            resolve_image_target(&ep, landscape_show),
            Some(("s-1".into(), "Primary", "sp-1".into()))
        );
        ep.series_primary_image_tag = None;
        assert_eq!(
            resolve_image_target(&ep, landscape_show),
            Some(("ep-1".into(), "Primary", "ep-p".into()))
        );

        // Thumb-only item requests Thumb; tagless item returns None.
        let thumb_only = BaseItemDto {
            id: Some("v-1".into()),
            image_tags: Some(HashMap::from([("Thumb".into(), "t-only".into())])),
            ..Default::default()
        };
        assert_eq!(
            resolve_image_target(&thumb_only, CardImageSource::Primary),
            Some(("v-1".into(), "Thumb", "t-only".into()))
        );
        let tagless = BaseItemDto {
            id: Some("e-1".into()),
            series_id: Some("s-empty".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_image_target(&tagless, CardImageSource::Primary),
            None
        );
        assert_eq!(resolve_image_target(&tagless, landscape_show), None);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn loaded_posters_keep_fixed_card_width() {
        gtk::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let flow = gtk::FlowBox::new();
        flow.set_halign(gtk::Align::Start);
        flow.set_max_children_per_line(8);
        let item = BaseItemDto {
            name: Some("A very long movie title that must not widen the card".repeat(3)),
            ..Default::default()
        };
        let mut cards = Vec::new();
        for (w, h) in [(600, 900), (1200, 600), (300, 900)] {
            let card = build(&api, &item, CARD_WIDTH, false, None, None);
            let content = card.clone();
            let frame = content
                .first_child()
                .unwrap()
                .downcast::<gtk::Overlay>()
                .unwrap();
            let picture = crate::ui::children(&frame)
                .into_iter()
                .find_map(|child| child.downcast::<gtk::Picture>().ok())
                .unwrap();
            let bytes = glib::Bytes::from_owned(vec![255u8; (w * h * 4) as usize]);
            let texture = gtk::gdk::MemoryTexture::new(
                w,
                h,
                gtk::gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                w as usize * 4,
            );
            picture.set_paintable(Some(&texture));
            flow.append(&card);
            cards.push((card, content, picture));
        }
        let window = gtk::Window::builder()
            .default_width(1200)
            .default_height(600)
            .child(&flow)
            .build();
        window.present();
        let context = glib::MainContext::default();
        let until = std::time::Instant::now() + std::time::Duration::from_millis(400);
        while std::time::Instant::now() < until {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for (card, content, picture) in cards {
            assert_eq!(
                content.width(),
                CARD_WIDTH,
                "card={}, cell={}, image={}x{}",
                card.width(),
                card.parent().unwrap().width(),
                picture.width(),
                picture.height()
            );
            assert_eq!(picture.width(), CARD_WIDTH);
            assert_eq!(picture.height(), CARD_WIDTH * 3 / 2);
            assert!(card.parent().unwrap().width() <= 220);
        }
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn card_progress_bar_sits_flush_at_bottom_edge() {
        adw::init().unwrap();
        let provider = gtk::CssProvider::new();
        provider.load_from_string(
            ":root { --accent-bg-color: #00ff00; } @define-color accent_bg_color #00ff00;",
        );
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().unwrap(),
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2,
        );
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let item = BaseItemDto {
            id: Some("ep1".into()),
            name: Some("Episode".into()),
            type_field: Some("Episode".into()),
            user_data: Some(crate::api::models::UserDataDto {
                played: Some(false),
                played_percentage: Some(60.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let card = build_landscape(&api, &item, "Episode", "S1E01", 224, true, None, None);
        let frame = card
            .widget
            .first_child()
            .unwrap()
            .downcast::<gtk::Overlay>()
            .unwrap();
        let picture = crate::ui::children(&frame)
            .into_iter()
            .find_map(|child| child.downcast::<gtk::Picture>().ok())
            .unwrap();
        let w = 224;
        let h = (224.0 * 9.0 / 16.0) as i32;
        // Solid bright magenta photo so any uncovered bottom gap shows immediately.
        let bytes = glib::Bytes::from_owned([255u8, 0, 255, 255].repeat((w * h) as usize));
        let texture = gtk::gdk::MemoryTexture::new(
            w,
            h,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            w as usize * 4,
        );
        picture.set_paintable(Some(&texture));

        let window = gtk::Window::builder()
            .default_width(400)
            .default_height(300)
            .child(&card.widget)
            .build();
        window.present();
        let context = glib::MainContext::default();
        let until = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while std::time::Instant::now() < until {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        frame.allocate(w, h, -1, None);
        frame.allocate(w, h, -1, None);
        let snapshot = gtk::Snapshot::new();
        let parent = frame.parent().unwrap();
        let bounds = frame.compute_bounds(&parent).unwrap();
        snapshot.translate(&gtk::graphene::Point::new(-bounds.x(), -bounds.y()));
        parent.snapshot_child(&frame, &snapshot);
        let renderer = gtk::gsk::CairoRenderer::new();
        renderer
            .realize_for_display(&gtk::gdk::Display::default().unwrap())
            .unwrap();
        let rendered = renderer.render_texture(
            snapshot.to_node().unwrap(),
            Some(&gtk::graphene::Rect::new(0.0, 0.0, w as f32, h as f32)),
        );
        let stride = rendered.width() as usize * 4;
        let mut buf = vec![0u8; stride * rendered.height() as usize];
        rendered.download(&mut buf, stride);
        renderer.unrealize();

        let sample = |x: usize, y: usize| -> (u8, u8, u8) {
            let off = y * stride + x * 4;
            let px = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap());
            (
                ((px >> 16) & 0xff) as u8,
                ((px >> 8) & 0xff) as u8,
                (px & 0xff) as u8,
            )
        };
        let bottom_y = (h - 1) as usize;
        // Left side (inside filled 60% progress): must be green accent on the bottom-most row!
        let (r, g, b) = sample((w / 4) as usize, bottom_y);
        assert!(
            g > 200 && r < 40 && b < 40,
            "progress bar left bottom row is not flush with accent color: rgb=({r},{g},{b})"
        );
        // Right side (unfilled trough): must NOT show bright magenta (255,0,255) photo!
        let (tr, tg, tb) = sample((w * 3 / 4) as usize, bottom_y);
        assert!(
            tr < 140 && tb < 140,
            "unfilled trough bottom row leaked photo underneath: rgb=({tr},{tg},{tb})"
        );
        window.close();
    }
}
