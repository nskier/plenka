#[cfg(test)]
use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::async_image::AsyncImage;
use crate::ui::media::{fully_watched, rounded_image_frame, WatchedIndicator};
use crate::ui::{Navigate, Play};

pub const CARD_WIDTH: i32 = 180;
pub const CARD_HEIGHT: i32 = 264;
const MEDIA_CARD_RADIUS: i32 = 8;

pub struct MediaCard {
    pub widget: gtk::Box,
    pub watched: WatchedIndicator,
}

/// Title + optional progress used to build a media card button.
pub fn subtitle_for(item: &BaseItemDto) -> String {
    match item.item_type() {
        "Series" => {
            if item.production_year.is_some() {
                format!("{}", item.production_year.unwrap())
            } else {
                String::new()
            }
        }
        "Movie" => {
            if item.production_year.is_some() {
                format!("{}", item.production_year.unwrap())
            } else {
                String::new()
            }
        }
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

/// A media card: thumbnail image over a title, with an optional progress
/// bar beneath (useful for the Continue Watching strip).
pub fn build(
    api: &Api,
    item: &BaseItemDto,
    width: i32,
    show_progress: bool,
    navigate: Option<Navigate>,
    play: Option<Play>,
) -> gtk::Box {
    ensure_landscape_css();
    let image = AsyncImage::new();
    let picture = image.picture.clone();
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_halign(gtk::Align::Fill);
    picture.set_valign(gtk::Align::Fill);
    picture.set_hexpand(false);
    picture.add_css_class("media-card-image");
    let frame = rounded_image_frame(&picture, width, width * 3 / 2);
    frame.add_css_class("media-card-frame");
    frame.set_overflow(gtk::Overflow::Hidden);

    let progress_pct = show_progress
        .then(|| item.user_data.as_ref()?.played_percentage)
        .flatten()
        .map(|pct| pct.clamp(0.0, 100.0));

    let title = gtk::Label::new(None);
    title.set_text(item.name.as_deref().unwrap_or(""));
    title.set_xalign(0.5);
    title.set_wrap(false);
    title.set_width_chars(1);
    title.set_max_width_chars(1);
    title.set_lines(1);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_hexpand(true);
    title.set_halign(gtk::Align::Fill);

    let hover_shade = gtk::Box::new(gtk::Orientation::Vertical, 0);
    hover_shade.add_css_class("media-card-hover-shade");
    hover_shade.set_hexpand(true);
    hover_shade.set_vexpand(true);
    frame.add_overlay(&hover_shade);

    let play_button = gtk::Button::from_icon_name("media-playback-start-symbolic");
    play_button.add_css_class("media-card-play");
    play_button.add_css_class("circular");
    play_button.set_halign(gtk::Align::Center);
    play_button.set_valign(gtk::Align::Center);
    play_button.set_tooltip_text(Some("Play"));
    let image_play = play.clone();
    frame.add_overlay(&play_button);
    if let Some(pct) = progress_pct {
        add_progress_overlay(&frame, width, pct);
    }
    WatchedIndicator::add_to(&frame, fully_watched(item));
    if let Some(play) = play {
        let item_id = item.id.clone().unwrap_or_default();
        let item_name = item.name.clone().unwrap_or_default();
        let item_type = item.item_type().to_string();
        play_button
            .connect_clicked(move |_| play(item_id.clone(), item_name.clone(), item_type.clone()));
    } else {
        play_button.set_visible(false);
    }

    let image_button = gtk::Button::new();
    image_button.set_child(Some(&frame));
    image_button.set_has_frame(false);
    image_button.add_css_class("flat");
    image_button.add_css_class("media-card-image-button");
    image_button.set_cursor_from_name(Some("pointer"));
    image_button.set_size_request(width, width * 3 / 2);
    if let Some(play) = image_play {
        let item_id = item.id.clone().unwrap_or_default();
        let item_name = item.name.clone().unwrap_or_default();
        let item_type = item.item_type().to_string();
        image_button
            .connect_clicked(move |_| play(item_id.clone(), item_name.clone(), item_type.clone()));
    }

    let boxed = gtk::Box::new(gtk::Orientation::Vertical, 5);
    boxed.set_size_request(width, -1);
    boxed.set_halign(gtk::Align::Start);
    boxed.set_hexpand(false);
    boxed.append(&image_button);
    let title_button = gtk::Button::new();
    title_button.set_has_frame(false);
    title_button.add_css_class("flat");
    title_button.add_css_class("media-card-title");
    title_button.set_tooltip_text(item.name.as_deref());
    title_button.set_size_request(width, -1);
    title_button.set_hexpand(true);
    title_button.set_halign(gtk::Align::Fill);
    title_button.set_cursor_from_name(Some("pointer"));
    title_button.set_child(Some(&title));
    if let Some(navigate) = navigate {
        let item_id = item.id.clone().unwrap_or_default();
        let item_name = item.name.clone().unwrap_or_default();
        let item_type = item.item_type().to_string();
        title_button.connect_clicked(move |_| {
            navigate(item_id.clone(), item_name.clone(), item_type.clone());
        });
    }
    boxed.append(&title_button);
    let subtitle = subtitle_for(item);
    if !subtitle.is_empty() {
        let label = gtk::Label::new(Some(&subtitle));
        label.set_xalign(0.5);
        label.set_wrap(false);
        label.set_width_chars(1);
        label.set_max_width_chars(1);
        label.set_lines(1);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_hexpand(true);
        label.set_halign(gtk::Align::Fill);
        label.add_css_class("dim-label");
        label.add_css_class("media-card-subtitle");
        boxed.append(&label);
    }

    let item_id = item.id.clone().unwrap_or_default();
    let tag = item.display_image_tag();
    image.load_item_image(api, &item_id, "Primary", tag, (width * 2) as u32);

    boxed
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
            let image_button = content
                .first_child()
                .unwrap()
                .downcast::<gtk::Button>()
                .unwrap();
            let frame = image_button
                .child()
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
    format!("{}{}", eps, num)
}

fn ensure_landscape_css() {
    static DONE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    DONE.get_or_init(|| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&format!(
            ".media-card-frame {{ border-radius: {MEDIA_CARD_RADIUS}px; }} \
             .media-card-image {{ border-radius: {MEDIA_CARD_RADIUS}px; }} \
             .media-card-image-button {{ padding: 0; border: 0; border-radius: {MEDIA_CARD_RADIUS}px; }} \
             .media-card-hover-shade {{ background-color: alpha(black, 0.52); opacity: 0; }} \
             .media-card-image-button:hover .media-card-hover-shade {{ opacity: 1; }} \
             .media-card-play {{ opacity: 0; min-width: 48px; min-height: 48px; padding: 12px; }} \
             .media-card-image-button:hover .media-card-play {{ opacity: 1; }} \
             .media-card-title {{ padding: 0; border: 0; background: transparent; box-shadow: none; }} \
             .media-card-title:hover, .media-card-title:active, .media-card-title:checked {{ background: transparent; box-shadow: none; }} \
             .media-card-subtitle {{ font-size: 0.85em; }} \
             .media-card-progress {{ min-height: {MEDIA_CARD_RADIUS}px; border-radius: 0 0 {MEDIA_CARD_RADIUS}px {MEDIA_CARD_RADIUS}px; }} \
             .media-card-progress trough {{ min-height: {MEDIA_CARD_RADIUS}px; border-radius: 0 0 {MEDIA_CARD_RADIUS}px {MEDIA_CARD_RADIUS}px; }} \
             .media-card-progress progress {{ min-height: {MEDIA_CARD_RADIUS}px; border-radius: 0 0 0 {MEDIA_CARD_RADIUS}px; }}"
        ));
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
}

fn add_progress_overlay(frame: &gtk::Overlay, width: i32, pct: f64) {
    if pct <= 0.0 {
        return;
    }
    let progress = gtk::ProgressBar::new();
    progress.set_fraction(pct / 100.0);
    progress.set_show_text(false);
    progress.set_size_request(width, MEDIA_CARD_RADIUS);
    progress.set_halign(gtk::Align::Fill);
    progress.set_valign(gtk::Align::End);
    progress.set_hexpand(true);
    progress.set_vexpand(false);
    progress.add_css_class("media-card-progress");
    frame.add_overlay(&progress);
    frame.set_clip_overlay(&progress, true);
}

/// A landscape home card: 16:9 rounded thumbnail with an optional progress
/// bar overlapping its bottom edge, plus centered title and subtitle lines.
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
    build_landscape_internal(
        api,
        item,
        title_text,
        subtitle_text,
        width,
        show_progress,
        navigate,
        play,
        None,
        false,
    )
}

pub fn build_landscape_with_episode_images(
    api: &Api,
    item: &BaseItemDto,
    title_text: &str,
    subtitle_text: &str,
    width: i32,
    show_progress: bool,
    navigate: Option<Navigate>,
    play: Option<Play>,
    use_episode_images: bool,
) -> gtk::Box {
    let image_item_id = (!use_episode_images)
        .then(|| item.series_id.clone())
        .flatten();
    build_landscape_internal(
        api,
        item,
        title_text,
        subtitle_text,
        width,
        show_progress,
        navigate,
        play,
        image_item_id,
        !use_episode_images && item.series_id.is_some(),
    )
    .widget
}

fn build_landscape_internal(
    api: &Api,
    item: &BaseItemDto,
    title_text: &str,
    subtitle_text: &str,
    width: i32,
    show_progress: bool,
    navigate: Option<Navigate>,
    play: Option<Play>,
    image_item_id: Option<String>,
    series_thumbnail: bool,
) -> MediaCard {
    ensure_landscape_css();
    let image = AsyncImage::new();
    let picture = image.picture.clone();
    let height = (width as f32 * 9.0 / 16.0) as i32;
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.add_css_class("media-card-image");

    let frame = rounded_image_frame(&picture, width, height);
    frame.add_css_class("media-card-frame");
    frame.set_overflow(gtk::Overflow::Hidden);
    frame.set_size_request(width, height);
    frame.set_halign(gtk::Align::Start);
    frame.set_hexpand(false);
    let progress_pct = show_progress
        .then(|| item.user_data.as_ref()?.played_percentage)
        .flatten()
        .map(|pct| pct.clamp(0.0, 100.0));

    let title = gtk::Label::new(Some(title_text));
    title.set_xalign(0.5);
    title.set_wrap(false);
    title.set_width_chars(1);
    title.set_max_width_chars(1);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title.set_hexpand(true);
    title.set_halign(gtk::Align::Fill);
    let hover_shade = gtk::Box::new(gtk::Orientation::Vertical, 0);
    hover_shade.add_css_class("media-card-hover-shade");
    hover_shade.set_hexpand(true);
    hover_shade.set_vexpand(true);
    frame.add_overlay(&hover_shade);
    let play_button = gtk::Button::from_icon_name("media-playback-start-symbolic");
    play_button.add_css_class("media-card-play");
    play_button.add_css_class("circular");
    play_button.set_halign(gtk::Align::Center);
    play_button.set_valign(gtk::Align::Center);
    let image_play = play.clone();
    if let Some(play) = play {
        let item_id = item.id.clone().unwrap_or_default();
        let item_name = item.name.clone().unwrap_or_default();
        let item_type = item.item_type().to_string();
        play_button
            .connect_clicked(move |_| play(item_id.clone(), item_name.clone(), item_type.clone()));
    } else {
        play_button.set_visible(false);
    }
    frame.add_overlay(&play_button);
    if let Some(pct) = progress_pct {
        add_progress_overlay(&frame, width, pct);
    }
    let watched = WatchedIndicator::add_to(&frame, fully_watched(item));
    let image_button = gtk::Button::new();
    image_button.set_child(Some(&frame));
    image_button.set_has_frame(false);
    image_button.add_css_class("flat");
    image_button.add_css_class("media-card-image-button");
    image_button.set_cursor_from_name(Some("pointer"));
    image_button.set_size_request(width, height);
    if let Some(play) = image_play {
        let item_id = item.id.clone().unwrap_or_default();
        let item_name = item.name.clone().unwrap_or_default();
        let item_type = item.item_type().to_string();
        image_button
            .connect_clicked(move |_| play(item_id.clone(), item_name.clone(), item_type.clone()));
    }

    let boxed = gtk::Box::new(gtk::Orientation::Vertical, 4);
    boxed.set_size_request(width, -1);
    boxed.set_halign(gtk::Align::Start);
    boxed.set_hexpand(false);
    boxed.append(&image_button);
    let title_button = gtk::Button::new();
    title_button.set_has_frame(false);
    title_button.add_css_class("flat");
    title_button.add_css_class("media-card-title");
    title_button.set_size_request(width, -1);
    title_button.set_halign(gtk::Align::Fill);
    title_button.set_cursor_from_name(Some("pointer"));
    title_button.set_child(Some(&title));
    if let Some(navigate) = navigate {
        let item_id = item.id.clone().unwrap_or_default();
        let item_name = item.name.clone().unwrap_or_default();
        let item_type = item.item_type().to_string();
        title_button.connect_clicked(move |_| {
            navigate(item_id.clone(), item_name.clone(), item_type.clone());
        });
    }
    boxed.append(&title_button);
    if !subtitle_text.is_empty() {
        let subtitle = gtk::Label::new(Some(subtitle_text));
        subtitle.set_xalign(0.5);
        subtitle.set_wrap(false);
        subtitle.set_width_chars(1);
        subtitle.set_max_width_chars(1);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
        subtitle.set_hexpand(true);
        subtitle.set_halign(gtk::Align::Fill);
        subtitle.add_css_class("dim-label");
        subtitle.add_css_class("media-card-subtitle");
        boxed.append(&subtitle);
    }

    let item_id = image_item_id.unwrap_or_else(|| item.id.clone().unwrap_or_default());
    let (kind, tag) = if series_thumbnail {
        ("Thumb", None)
    } else if item_id != item.id.clone().unwrap_or_default() {
        ("Primary", None)
    } else {
        match item.image_tag("Thumb") {
            Some(tag) => ("Thumb", Some(tag)),
            None => ("Primary", item.display_image_tag()),
        }
    };
    image.load_item_image(api, &item_id, kind, tag, (width * 2) as u32);

    MediaCard {
        widget: boxed,
        watched,
    }
}
