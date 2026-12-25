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
    pub item: &'a Arc<BaseItemDto>,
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
    item: &Arc<BaseItemDto>,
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
    item: &Arc<BaseItemDto>,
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

fn wrap_play_button(frame: &gtk::Overlay, play: Play, item: Arc<BaseItemDto>) -> gtk::Button {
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
    button.set_child(Some(frame));
    button.connect_clicked(move |_| {
        play(
            item.id.clone().unwrap_or_default(),
            item.name.clone().unwrap_or_default(),
            item.item_type().to_string(),
        );
    });

    let shade: Rc<RefCell<Option<gtk::Box>>> = Rc::new(RefCell::new(None));
    button.connect_state_flags_changed(move |button, _| {
        let Some(frame) = button.child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let active = button
            .state_flags()
            .intersects(gtk::StateFlags::PRELIGHT | gtk::StateFlags::FOCUS_VISIBLE);
        if active {
            if shade.borrow().is_some() {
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
            *shade.borrow_mut() = Some(box_.clone());
            frame.add_overlay(&box_);
            frame.set_measure_overlay(&box_, false);
        } else {
            let existing = shade.borrow_mut().take();
            if let Some(existing) = existing {
                frame.remove_overlay(&existing);
            }
        }
    });
    button
}

pub fn build_card(options: CardOptions<'_>) -> MediaCard {
    style::ensure_registered();

    let (height, box_spacing, title_tooltip) = match options.aspect {
        CardAspect::Portrait => (options.width * 3 / 2, 5, options.item.name.as_deref()),
        CardAspect::Landscape => ((options.width as f32 * 9.0 / 16.0) as i32, 4, None),
    };

    let image = AsyncImage::new();
    let picture = image.picture.clone();
    picture.set_hexpand(false);

    let frame = rounded_image_frame(&picture, options.width, height);
    frame.add_css_class("media-card-frame");
    frame.set_hexpand(false);

    let progress_pct = options
        .show_progress
        .then(|| options.item.user_data.as_ref()?.played_percentage)
        .flatten()
        .map(|pct| pct.clamp(0.0, 100.0));

    if let Some(pct) = progress_pct {
        add_progress_overlay(&frame, pct);
    }
    let is_watched = fully_watched(options.item);
    let watched = if is_watched || options.track_watched {
        Some(WatchedIndicator::add_to(&frame, is_watched))
    } else {
        None
    };

    let boxed = gtk::Box::new(gtk::Orientation::Vertical, box_spacing);
    boxed.set_size_request(options.width, -1);
    boxed.set_halign(gtk::Align::Start);
    boxed.set_hexpand(false);
    if let Some(play) = options.play {
        let button = wrap_play_button(&frame, play, Arc::clone(options.item));
        boxed.append(&button);
    } else {
        boxed.append(&frame);
    }

    let text_xalign = card_text_xalign();
    let title = gtk::Label::new(Some(options.title));
    title.set_xalign(text_xalign);
    title.set_wrap(false);
    title.set_width_chars(1);
    title.set_max_width_chars(1);
    title.set_lines(1);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_hexpand(true);
    title.set_halign(gtk::Align::Fill);

    let title_button = gtk::Button::new();
    title_button.set_has_frame(false);
    title_button.add_css_class("flat");
    title_button.add_css_class("media-card-title");
    title_button.set_tooltip_text(title_tooltip);
    title_button.set_size_request(options.width, -1);
    title_button.set_hexpand(true);
    title_button.set_halign(gtk::Align::Fill);
    title_button.set_child(Some(&title));
    if let Some(navigate) = options.navigate {
        title_button.set_cursor_from_name(Some("pointer"));
        let item = Arc::clone(options.item);
        title_button.connect_clicked(move |_| {
            navigate(
                item.id.clone().unwrap_or_default(),
                item.name.clone().unwrap_or_default(),
                item.item_type().to_string(),
            );
        });
    }
    boxed.append(&title_button);

    if !options.subtitle.is_empty() {
        let subtitle = gtk::Label::new(Some(options.subtitle));
        subtitle.set_xalign(text_xalign);
        subtitle.set_wrap(false);
        subtitle.set_width_chars(1);
        subtitle.set_max_width_chars(1);
        subtitle.set_lines(1);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
        subtitle.set_hexpand(true);
        subtitle.set_halign(gtk::Align::Fill);
        subtitle.add_css_class("media-card-subtitle");
        boxed.append(&subtitle);
    }

    let (image_item_id, kind, tag) = resolve_image_target(options.item, options.image_source);
    image.load_item_image(
        options.api,
        &image_item_id,
        kind,
        tag,
        (options.width * 2) as u32,
    );

    MediaCard {
        widget: boxed,
        watched,
    }
}

fn resolve_image_target(
    item: &BaseItemDto,
    source: CardImageSource,
) -> (String, &'static str, Option<String>) {
    let own_id = item.id.clone().unwrap_or_default();
    match source {
        CardImageSource::Primary => (own_id, "Primary", item.display_image_tag()),
        CardImageSource::Landscape { use_episode_images } => {
            if !use_episode_images {
                if let Some(series_id) = item.series_id.as_ref().filter(|id| !id.is_empty()) {
                    return (series_id.clone(), "Thumb", None);
                }
            }
            match item.image_tag("Thumb") {
                Some(tag) => (own_id, "Thumb", Some(tag)),
                None => (own_id, "Primary", item.display_image_tag()),
            }
        }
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
        let item = Arc::new(BaseItemDto {
            name: Some("A very long movie title that must not widen the card".repeat(3)),
            ..Default::default()
        });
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
        let item = Arc::new(BaseItemDto {
            id: Some("ep1".into()),
            name: Some("Episode".into()),
            type_field: Some("Episode".into()),
            user_data: Some(crate::api::models::UserDataDto {
                played: Some(false),
                played_percentage: Some(60.0),
                ..Default::default()
            }),
            ..Default::default()
        });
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
        let play: Play = Rc::new(move |_, _, _| played_cb.set(played_cb.get() + 1));
        let item = Arc::new(BaseItemDto {
            id: Some("movie-1".into()),
            name: Some("Dune: Part Two".into()),
            type_field: Some("Movie".into()),
            production_year: Some(2024),
            ..Default::default()
        });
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
