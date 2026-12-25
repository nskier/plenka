use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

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
    pub watched: Option<WatchedIndicator>,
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
    pub track_watched: bool,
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
        track_watched: false,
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
        track_watched: true,
        navigate,
        play,
        image_source: CardImageSource::Landscape {
            use_episode_images: true,
        },
    })
}

fn attach_lazy_hover(
    button: &gtk::Button,
    can_play: Rc<Cell<bool>>,
) -> Rc<RefCell<Option<gtk::Box>>> {
    let shade: Rc<RefCell<Option<gtk::Box>>> = Rc::new(RefCell::new(None));
    let shade_cb = shade.clone();
    button.connect_state_flags_changed(move |button, _| {
        let Some(frame) = button.child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let active = can_play.get()
            && button
                .state_flags()
                .intersects(gtk::StateFlags::PRELIGHT | gtk::StateFlags::FOCUS_VISIBLE);
        if active {
            if shade_cb.borrow().is_some() {
                return;
            }
            let icon = gtk::Image::from_icon_name("media-playback-start-symbolic");
            icon.set_pixel_size(20);
            icon.add_css_class("media-card-play");
            icon.set_halign(gtk::Align::Center);
            icon.set_valign(gtk::Align::Center);
            icon.set_hexpand(true);
            icon.set_vexpand(true);
            icon.set_can_target(false);

            let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
            box_.add_css_class("media-card-hover-shade");
            box_.set_hexpand(true);
            box_.set_vexpand(true);
            box_.set_can_target(false);
            box_.append(&icon);
            *shade_cb.borrow_mut() = Some(box_.clone());
            frame.add_overlay(&box_);
            frame.set_measure_overlay(&box_, false);
        } else if let Some(existing) = shade_cb.borrow_mut().take() {
            frame.remove_overlay(&existing);
        }
    });
    shade
}

struct CardShell {
    root: gtk::Box,
    frame: gtk::Overlay,
    image_button: Option<gtk::Button>,
    can_play: Rc<Cell<bool>>,
    hover_shade: Rc<RefCell<Option<gtk::Box>>>,
    image: AsyncImage,
    watched: RefCell<Option<WatchedIndicator>>,
    title: gtk::Label,
    title_button: gtk::Button,
    subtitle: Option<gtk::Label>,
}

impl CardShell {
    fn new(
        width: i32,
        height: i32,
        box_spacing: i32,
        with_play_button: bool,
        with_subtitle: bool,
    ) -> Self {
        style::ensure_registered();

        let image = AsyncImage::new();
        image.picture.set_hexpand(false);

        let frame = rounded_image_frame(&image.picture, width, height);
        frame.add_css_class("media-card-frame");
        frame.set_hexpand(false);

        let can_play = Rc::new(Cell::new(with_play_button));
        let (image_button, hover_shade) = if with_play_button {
            let button = gtk::Button::new();
            button.set_has_frame(false);
            button.add_css_class("flat");
            button.add_css_class("media-card-image-button");
            button.set_halign(gtk::Align::Start);
            button.set_hexpand(false);
            button.set_focus_on_click(false);
            button.set_cursor_from_name(Some("pointer"));
            button.set_tooltip_text(Some("Play"));
            button.update_property(&[gtk::accessible::Property::Label("Play")]);
            button.set_child(Some(&frame));
            let shade = attach_lazy_hover(&button, can_play.clone());
            (Some(button), shade)
        } else {
            (None, Rc::new(RefCell::new(None)))
        };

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

        let root = gtk::Box::new(gtk::Orientation::Vertical, box_spacing);
        root.set_size_request(width, -1);
        root.set_halign(gtk::Align::Start);
        root.set_valign(gtk::Align::Start);
        root.set_hexpand(false);
        if let Some(button) = &image_button {
            root.append(button);
        } else {
            root.append(&frame);
        }
        root.append(&title_button);

        let subtitle = if with_subtitle {
            let label = make_label(&["media-card-subtitle"]);
            label.set_visible(false);
            root.append(&label);
            Some(label)
        } else {
            None
        };

        Self {
            root,
            frame,
            image_button,
            can_play,
            hover_shade,
            image,
            watched: RefCell::new(None),
            title,
            title_button,
            subtitle,
        }
    }

    fn clear_hover_shade(&self) {
        if let Some(existing) = self.hover_shade.borrow_mut().take() {
            self.frame.remove_overlay(&existing);
        }
    }

    fn set_watched(&self, watched: bool, force_create: bool) {
        let mut slot = self.watched.borrow_mut();
        if let Some(indicator) = slot.as_ref() {
            indicator.set_watched(watched);
        } else if watched || force_create {
            *slot = Some(WatchedIndicator::add_to(&self.frame, watched));
        }
    }

    fn connect_actions(&self, on_play: impl Fn() + 'static, on_nav: impl Fn() + 'static) {
        if let Some(button) = &self.image_button {
            let can_play = self.can_play.clone();
            button.connect_clicked(move |_| {
                if can_play.get() {
                    on_play();
                }
            });
        }
        self.title_button.connect_clicked(move |_| on_nav());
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
        track_watched: bool,
        image_source: CardImageSource,
    ) {
        let xalign = card_text_xalign();
        self.title.set_xalign(xalign);
        self.title.set_text(title);
        self.title_button.set_tooltip_text(title_tooltip);
        self.title_button
            .set_cursor_from_name(has_navigate.then_some("pointer"));

        if let Some(sub) = &self.subtitle {
            sub.set_xalign(xalign);
            sub.set_text(subtitle);
            sub.set_visible(!subtitle.is_empty());
        }

        self.can_play.set(has_play);
        if !has_play {
            self.clear_hover_shade();
        }
        if let Some(button) = &self.image_button {
            button.set_cursor_from_name(has_play.then_some("pointer"));
            button.set_tooltip_text(has_play.then_some("Play"));
        }
        self.set_watched(fully_watched(item), track_watched);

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
    let (has_nav, has_play) = (options.navigate.is_some(), options.play.is_some());
    let shell = CardShell::new(
        options.width,
        height,
        box_spacing,
        has_play,
        !options.subtitle.is_empty(),
    );
    if let Some(pct) = options
        .show_progress
        .then(|| options.item.user_data.as_ref()?.played_percentage)
        .flatten()
        .map(|pct| pct.clamp(0.0, 100.0))
    {
        add_progress_overlay(&shell.frame, pct);
    }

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
        options.track_watched,
        options.image_source,
    );
    MediaCard {
        widget: shell.root,
        watched: shell.watched.into_inner(),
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
    bound: Rc<RefCell<Option<Arc<BaseItemDto>>>>,
}

impl PortraitCardCell {
    pub(crate) fn new(
        width: i32,
        editorial: bool,
        navigate: Rc<RefCell<Option<Navigate>>>,
        play: Rc<RefCell<Option<Play>>>,
    ) -> Self {
        let shell = CardShell::new(width, width * 3 / 2, 5, true, true);
        shell.root.set_halign(if editorial {
            gtk::Align::Start
        } else {
            gtk::Align::Center
        });
        let bound: Rc<RefCell<Option<Arc<BaseItemDto>>>> = Default::default();
        let (play_b, nav_b) = (bound.clone(), bound.clone());
        shell.connect_actions(
            move || {
                if let (Some(cb), Some(item)) = (play.borrow().clone(), play_b.borrow().clone()) {
                    cb((*item).clone());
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
        item: &Arc<BaseItemDto>,
        width: i32,
        has_navigate: bool,
        has_play: bool,
    ) {
        let name = item.name.as_deref().unwrap_or("");
        *self.bound.borrow_mut() = Some(Arc::clone(item));
        self.shell.image.clear();
        self.shell.clear_hover_shade();
        self.shell.bind_content(
            api,
            item,
            width,
            name,
            item.name.as_deref(),
            &subtitle_for(item),
            has_navigate,
            has_play,
            false,
            CardImageSource::Primary,
        );
    }

    pub(crate) fn unbind(&self) {
        *self.bound.borrow_mut() = None;
        self.shell.image.clear();
        self.shell.can_play.set(false);
        self.shell.clear_hover_shade();
        self.shell.title_button.set_tooltip_text(None);
        self.shell.set_watched(false, false);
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

    fn count_widgets(root: &impl IsA<gtk::Widget>) -> usize {
        1 + crate::ui::children(root)
            .iter()
            .map(count_widgets)
            .sum::<usize>()
    }

    fn inspect_gsk(node: &gtk::gsk::RenderNode, depth: usize, stats: &mut (usize, usize, usize)) {
        use gtk::gsk::{self, RenderNodeType as T};
        stats.0 += 1;
        if matches!(
            node.node_type(),
            T::OutsetShadowNode | T::BlurNode | T::OpacityNode
        ) {
            stats.1 += 1;
        }
        let next = if node.is::<gsk::RoundedClipNode>() {
            stats.2 = stats.2.max(depth + 1);
            depth + 1
        } else {
            depth
        };
        if let Some(c) = node.downcast_ref::<gsk::ContainerNode>() {
            for i in 0..c.n_children() {
                inspect_gsk(&c.child(i), next, stats);
            }
        } else if let Some(ch) = node
            .downcast_ref::<gsk::ClipNode>()
            .map(|n| n.child())
            .or_else(|| {
                node.downcast_ref::<gsk::RoundedClipNode>()
                    .map(|n| n.child())
            })
            .or_else(|| node.downcast_ref::<gsk::TransformNode>().map(|n| n.child()))
            .or_else(|| node.downcast_ref::<gsk::OpacityNode>().map(|n| n.child()))
            .or_else(|| node.downcast_ref::<gsk::ShadowNode>().map(|n| n.child()))
            .or_else(|| node.downcast_ref::<gsk::BlurNode>().map(|n| n.child()))
        {
            inspect_gsk(&ch, next, stats);
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn lean_idle_media_cards_avoid_dummy_box_blur_shadows_and_eager_hover_widgets() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let played = Rc::new(Cell::new(0u32));
        let played_cb = played.clone();
        let nav: Navigate = Rc::new(|_, _, _| {});
        let play: Play = Rc::new(move |_| played_cb.set(played_cb.get() + 1));
        let item = BaseItemDto {
            id: Some("movie-1".into()),
            name: Some("Dune: Part Two".into()),
            type_field: Some("Movie".into()),
            production_year: Some(2024),
            ..Default::default()
        };
        let tex = gtk::gdk::MemoryTexture::new(
            180,
            270,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(vec![128u8; 180 * 270 * 4]),
            180 * 4,
        );
        let ctx = glib::MainContext::default();
        for editorial in [false, true] {
            let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
            if editorial {
                root.add_css_class("editorial-page");
                root.add_css_class("canvas-dark");
            }
            let c = build(
                &api,
                &item,
                CARD_WIDTH,
                false,
                Some(nav.clone()),
                Some(play.clone()),
            );
            let btn = c.first_child().unwrap().downcast::<gtk::Button>().unwrap();
            let frame = btn.child().unwrap().downcast::<gtk::Overlay>().unwrap();
            assert_eq!(btn.accessible_role(), gtk::AccessibleRole::Button);
            assert!(frame.child().is_none() && count_widgets(&c) <= 7);
            crate::ui::children(&frame)[0]
                .clone()
                .downcast::<gtk::Picture>()
                .unwrap()
                .set_paintable(Some(&tex));
            root.append(&c);
            let win = gtk::Window::builder()
                .default_width(400)
                .default_height(400)
                .child(&root)
                .build();
            win.present();
            gtk::prelude::GtkWindowExt::set_focus(&win, gtk::Widget::NONE);
            while ctx.pending() {
                ctx.iteration(false);
            }
            root.allocate(400, 400, -1, None);
            c.allocate(CARD_WIDTH, 320, -1, None);
            let snap = gtk::Snapshot::new();
            root.snapshot_child(&c, &snap);
            let mut stats = (0, 0, 0);
            inspect_gsk(&snap.to_node().unwrap(), 0, &mut stats);
            assert_eq!(
                stats.1, 0,
                "idle blur/shadow/opacity (editorial={editorial})"
            );
            assert!(stats.2 <= 1 && stats.0 <= 12, "gsk stats={stats:?}");
            if !editorial {
                btn.set_state_flags(gtk::StateFlags::PRELIGHT, false);
                assert_eq!(crate::ui::children(&frame).len(), 2);
                btn.unset_state_flags(gtk::StateFlags::PRELIGHT);
                assert_eq!(crate::ui::children(&frame).len(), 1);
                assert!(btn.activate());
                let end = std::time::Instant::now() + std::time::Duration::from_millis(600);
                while played.get() == 0 && std::time::Instant::now() < end {
                    while ctx.pending() {
                        ctx.iteration(false);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert_eq!(played.get(), 1);
            }
            win.close();
        }
    }
}
