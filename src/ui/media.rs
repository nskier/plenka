use adw::{gtk, prelude::*};

use crate::api::models::BaseItemDto;

/// A fixed-size thumbnail whose image is cropped and clipped to rounded corners.
pub fn rounded_image_frame(picture: &gtk::Picture, width: i32, height: i32) -> gtk::Overlay {
    ensure_media_css();
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_halign(gtk::Align::Fill);
    picture.set_valign(gtk::Align::Fill);
    let frame = gtk::Overlay::new();
    frame.add_css_class("media-image-frame");
    frame.set_size_request(width, height);
    frame.set_halign(gtk::Align::Start);
    frame.set_valign(gtk::Align::Center);
    frame.set_overflow(gtk::Overflow::Hidden);
    frame.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));
    frame.add_overlay(picture);
    frame.set_measure_overlay(picture, false);
    frame.set_clip_overlay(picture, true);
    frame
}

#[derive(Clone)]
pub struct WatchedIndicator {
    pub widget: gtk::Box,
}

impl WatchedIndicator {
    pub fn new(watched: bool) -> Self {
        ensure_media_css();
        let widget = gtk::Box::builder()
            .accessible_role(gtk::AccessibleRole::Img)
            .build();
        widget.add_css_class("watched-indicator");
        widget.set_size_request(16, 16);
        widget.set_halign(gtk::Align::End);
        widget.set_valign(gtk::Align::Start);
        widget.set_margin_top(8);
        widget.set_margin_end(8);
        widget.set_can_target(false);
        let indicator = Self { widget };
        indicator.set_watched(watched);
        indicator
    }

    pub fn add_to(frame: &gtk::Overlay, watched: bool) -> Self {
        let indicator = Self::new(watched);
        frame.add_overlay(&indicator.widget);
        frame.set_measure_overlay(&indicator.widget, false);
        indicator
    }

    pub fn add_to_season(frame: &gtk::Overlay, watched: bool) -> Self {
        let indicator = Self::add_to(frame, watched);
        indicator.widget.add_css_class("season-watched-indicator");
        indicator.widget.set_size_request(10, 10);
        indicator.widget.set_margin_top(6);
        indicator.widget.set_margin_end(6);
        indicator
    }

    pub fn set_watched(&self, watched: bool) {
        self.widget.set_visible(watched);
        self.widget.set_tooltip_text(Some("Fully watched"));
        self.widget
            .update_property(&[gtk::accessible::Property::Label("Fully watched")]);
    }
}

pub fn fully_watched(item: &BaseItemDto) -> bool {
    let Some(data) = &item.user_data else {
        return false;
    };
    if matches!(item.item_type(), "Season" | "Series" | "BoxSet")
        && data.unplayed_item_count.is_some_and(|count| count > 0)
    {
        return false;
    }
    data.played.unwrap_or(false)
}

pub fn season_fully_watched(season: &BaseItemDto, episodes: &[BaseItemDto]) -> bool {
    let Some(id) = season.id.as_deref() else {
        return fully_watched(season);
    };
    let matching = episodes
        .iter()
        .filter(|episode| {
            episode
                .season_id
                .as_deref()
                .or(episode.parent_id.as_deref())
                == Some(id)
        })
        .collect::<Vec<_>>();
    if matching.is_empty() {
        fully_watched(season)
    } else if !matching.iter().all(|episode| fully_watched(episode)) {
        false
    } else if season
        .child_count
        .is_some_and(|count| count > matching.len() as i64)
    {
        fully_watched(season)
    } else {
        true
    }
}

#[cfg(test)]
mod watched_contract_tests {
    use super::*;
    use crate::api::models::UserDataDto;

    fn episode(season: &str, played: Option<bool>) -> BaseItemDto {
        BaseItemDto {
            type_field: Some("Episode".into()),
            parent_id: Some(season.into()),
            user_data: Some(UserDataDto {
                played,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_season_is_watched_only_when_all_its_episodes_are_watched() {
        let season = BaseItemDto {
            id: Some("season-a".into()),
            type_field: Some("Season".into()),
            child_count: Some(2),
            ..Default::default()
        };
        let mut episodes = vec![
            episode("season-a", Some(true)),
            episode("season-a", Some(false)),
            episode("season-b", Some(false)),
        ];
        assert!(!season_fully_watched(&season, &episodes));
        episodes[1].user_data.as_mut().unwrap().played = Some(true);
        assert!(season_fully_watched(&season, &episodes));
        episodes[1].user_data.as_mut().unwrap().played = None;
        assert!(!season_fully_watched(&season, &episodes));
        assert!(
            !season_fully_watched(&season, &episodes[..1]),
            "a partial episode list must not mark the season complete"
        );
        assert!(
            !season_fully_watched(&season, &[]),
            "an unknown/empty season must not count as watched"
        );
    }

    #[test]
    fn watched_summary_excludes_partial_progress_and_remaining_unplayed_items() {
        let mut item = episode("season-a", Some(false));
        item.user_data.as_mut().unwrap().played_percentage = Some(99.0);
        assert!(!fully_watched(&item));
        item.type_field = Some("Series".into());
        item.user_data.as_mut().unwrap().played = Some(true);
        item.user_data.as_mut().unwrap().unplayed_item_count = Some(1);
        assert!(!fully_watched(&item));
        item.user_data.as_mut().unwrap().unplayed_item_count = Some(0);
        assert!(fully_watched(&item));
    }
}

#[cfg(test)]
mod rendering_tests {
    use super::*;

    fn settle() {
        let context = adw::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn pixels(widget: &impl IsA<gtk::Widget>, width: i32, height: i32) -> (usize, Vec<u8>) {
        let widget = widget.as_ref();
        // Broadway may leave a layout request pending until a browser connects.
        // Resolve it before taking an offscreen snapshot.
        widget.allocate(width, height, -1, None);
        widget.allocate(width, height, -1, None);
        widget.queue_draw();
        let snapshot = gtk::Snapshot::new();
        let parent = widget.parent().unwrap();
        let bounds = widget.compute_bounds(&parent).unwrap();
        snapshot.translate(&gtk::graphene::Point::new(-bounds.x(), -bounds.y()));
        parent.snapshot_child(widget, &snapshot);
        let renderer = gtk::gsk::CairoRenderer::new();
        renderer
            .realize_for_display(&gtk::gdk::Display::default().unwrap())
            .unwrap();
        let texture = renderer.render_texture(
            snapshot.to_node().unwrap(),
            Some(&gtk::graphene::Rect::new(
                0.0,
                0.0,
                widget.width() as f32,
                widget.height() as f32,
            )),
        );
        let stride = texture.width() as usize * 4;
        let mut pixels = vec![0; stride * texture.height() as usize];
        texture.download(&mut pixels, stride);
        renderer.unrealize();
        (stride, pixels)
    }

    fn pixel(image: &(usize, Vec<u8>), x: usize, y: usize) -> [u8; 4] {
        image.1[y * image.0 + x * 4..y * image.0 + x * 4 + 4]
            .try_into()
            .unwrap()
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn thumbnail_corners_and_watched_marker_contrast_render_correctly() {
        adw::init().unwrap();
        let provider = gtk::CssProvider::new();
        provider.load_from_string(
            "@define-color window_bg_color #000000; @define-color accent_bg_color #ff00ff;",
        );
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().unwrap(),
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        let bytes = adw::glib::Bytes::from_owned([255u8, 0, 255, 255].repeat(160 * 90));
        let texture = gtk::gdk::MemoryTexture::new(
            160,
            90,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            160 * 4,
        );
        let picture = gtk::Picture::for_paintable(&texture);
        let frame = rounded_image_frame(&picture, 160, 90);
        let indicator = WatchedIndicator::add_to(&frame, false);
        let window = gtk::Window::builder().child(&frame).build();
        window.present();
        settle();
        let plain = pixels(&frame, 160, 90);
        assert_eq!(pixel(&plain, 0, 0)[3], 0, "thumbnail corner is not clipped");
        assert_eq!(pixel(&plain, 80, 45)[3], 255);
        indicator.set_watched(true);
        settle();
        let marked = pixels(&frame, 160, 90);
        let bounds = indicator.widget.compute_bounds(&frame).unwrap();
        let x = bounds.x().round() as usize;
        let y = (bounds.y() + bounds.height() / 2.0).round() as usize;
        assert!(
            pixel(&marked, x, y)[0] < pixel(&plain, x, y)[0],
            "the marker rim needs contrast over matching artwork"
        );
        assert_ne!(marked.1, plain.1);
        provider.load_from_string(
            "@define-color window_bg_color #000000; @define-color accent_bg_color #00ff00;",
        );
        indicator.widget.queue_draw();
        settle();
        let recolored = pixels(&frame, 160, 90);
        let center_x = (bounds.x() + bounds.width() / 2.0).round() as usize;
        let center = pixel(&recolored, center_x, y);
        assert!(
            center[1] > 240 && center[0] < 10 && center[2] < 10,
            "marker did not follow the accent color: {center:?}"
        );
        indicator.set_watched(false);
        settle();
        assert_eq!(
            pixels(&frame, 160, 90).1,
            plain.1,
            "an unwatched item must have no marker"
        );
        window.close();
    }
}

fn ensure_media_css() {
    static DONE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    DONE.get_or_init(|| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(
            ".series-episode-overview { font-size: 0.9em; }
             .media-image-frame { border-radius: 8px; }
             .watched-indicator { min-width: 14px; min-height: 14px; border: 1px solid alpha(black, 0.65); border-radius: 999px; background: @accent_bg_color; box-shadow: 0 1px 3px alpha(black, 0.45); }
             .watched-indicator.season-watched-indicator { min-width: 10px; min-height: 10px; border: 0; box-shadow: none; }"
        );
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
    });
}
