use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use adw::prelude::*;
use anyhow::Context;
use async_channel::bounded;
use futures::{stream, StreamExt, TryStreamExt};

use crate::api::models::{BaseItemDto, MediaSourceInfo, MediaStream, TrickplayInfo};
use crate::api::Api;
use crate::config::{cache_dir, cache_key, enforce_cache_limit, StoredConfig};
use crate::playback;
use crate::ui::async_image::AsyncImage;
use crate::ui::media::{rounded_image_frame, WatchedIndicator};
use crate::ui::media_page::{ArtworkFrame, MediaPage, PageLayout};
use crate::ui::{runtime, set_play_button_content, Navigate, Play};

#[derive(Default)]
struct PlayState {
    item_id: String,
    aid: Option<i64>,
    sid: Option<i64>,
    subtitle_off: bool,
    external_sub: Option<String>,
    resume_ticks: Option<i64>,
    item: Option<BaseItemDto>,
}

#[derive(Clone)]
struct DetailPoster {
    frame: gtk::Stack,
    wide: ArtworkFrame,
    narrow: ArtworkFrame,
}

impl DetailPoster {
    fn new(picture: &gtk::Picture) -> Self {
        let wide = ArtworkFrame::new(picture);
        let narrow_picture = gtk::Picture::new();
        picture
            .bind_property("paintable", &narrow_picture, "paintable")
            .sync_create()
            .build();
        let narrow = ArtworkFrame::new(&narrow_picture);
        narrow.set_shape(180, 2.0 / 3.0);
        let frame = gtk::Stack::new();
        frame.set_hhomogeneous(false);
        frame.set_vhomogeneous(false);
        frame.set_halign(gtk::Align::Start);
        frame.set_valign(gtk::Align::Center);
        frame.add_named(&wide, Some("wide"));
        frame.add_named(&narrow, Some("narrow"));
        frame.set_visible_child_name("wide");
        Self {
            frame,
            wide,
            narrow,
        }
    }

    fn set_item(&self, item: &BaseItemDto) {
        let episode = item.item_type() == "Episode";
        let ratio = if episode {
            16.0 / 9.0
        } else {
            item.primary_image_aspect_ratio
                .filter(|ratio| ratio.is_finite() && *ratio > 0.0 && *ratio < 1.0)
                .unwrap_or(2.0 / 3.0)
        };
        for (frame, mut width, max_height) in if episode {
            [(&self.wide, 420, 360.0), (&self.narrow, 320, 270.0)]
        } else {
            [(&self.wide, 240, 360.0), (&self.narrow, 180, 270.0)]
        } {
            if !episode {
                width = width.min((max_height * ratio).round().max(1.0) as i32);
            }
            frame.set_shape(width, ratio);
        }
    }
}

#[cfg(test)]
mod artwork_layout_tests {
    use super::*;

    fn allocate_artwork(poster: &gtk::Stack) {
        // Resolve the selected artwork layout without needing a Broadway browser
        // to drive another paint/layout frame.
        let child = poster.visible_child().unwrap();
        let width = child.measure(gtk::Orientation::Horizontal, -1).1;
        let height = child.measure(gtk::Orientation::Vertical, width).1;
        poster.allocate(width, height, -1, None);
    }

    fn settle() {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn movie_posters_stay_portrait_and_episode_thumbnails_stay_landscape() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = DetailView::new(api.clone());
        let movie = BaseItemDto {
            name: Some("Movie".into()),
            type_field: Some("Movie".into()),
            primary_image_aspect_ratio: Some(2.0 / 3.0),
            ..Default::default()
        };
        view.inner
            .borrow_mut()
            .populate(&api, &movie, &view.play_state);
        let poster = view.inner.borrow().poster_layout.frame.clone();
        let artwork = glib::Bytes::from_owned(vec![255u8; 600 * 900 * 4]);
        let texture = gtk::gdk::MemoryTexture::new(
            600,
            900,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &artwork,
            600 * 4,
        );
        view.inner
            .borrow()
            .poster
            .picture
            .set_paintable(Some(&texture));
        let window = gtk::Window::builder()
            .default_width(1300)
            .default_height(800)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        window.allocate(1300, 800, -1, None);
        view.widget.allocate(1300, 800, -1, None);
        settle();
        view.widget.allocate(1300, 800, -1, None);
        allocate_artwork(&poster);
        assert!(
            poster.height() > poster.width(),
            "movie artwork became landscape: {}x{}",
            poster.width(),
            poster.height()
        );
        assert!((poster.width() as f64 / poster.height() as f64 - 2.0 / 3.0).abs() < 0.01);
        assert!(
            poster.parent().unwrap().height() >= poster.height(),
            "the foreground header must allocate space for the poster"
        );
        let wide_width = poster.width();
        let was_wide = poster.visible_child_name().as_deref() == Some("wide");
        window.set_child(gtk::Widget::NONE);
        let narrow = adw::Clamp::new();
        narrow.set_maximum_size(700);
        narrow.set_tightening_threshold(700);
        narrow.set_child(Some(&view.widget));
        window.set_child(Some(&narrow));
        narrow.allocate(window.width(), window.height(), -1, None);
        settle();
        narrow.allocate(window.width(), window.height(), -1, None);
        settle();
        allocate_artwork(&poster);
        assert!(
            if was_wide { poster.width() < wide_width } else { poster.width() <= wide_width },
            "poster did not respond to the narrow layout: actual={}x{}, requested={}x{}, viewport={}, narrow={}",
            poster.width(), poster.height(), poster.width_request(), poster.height_request(),
            view.widget.width(), poster.visible_child_name().as_deref() == Some("narrow")
        );
        assert!(
            poster.height() > poster.width(),
            "narrow movie artwork became landscape"
        );
        assert!((poster.width() as f64 / poster.height() as f64 - 2.0 / 3.0).abs() < 0.01);
        assert!(
            poster.parent().unwrap().height() >= poster.height(),
            "the narrow foreground header must allocate space for the poster"
        );
        let episode = BaseItemDto {
            name: Some("Episode".into()),
            type_field: Some("Episode".into()),
            ..Default::default()
        };
        view.inner
            .borrow_mut()
            .populate(&api, &episode, &view.play_state);
        narrow.allocate(window.width(), window.height(), -1, None);
        settle();
        allocate_artwork(&poster);
        assert!(
            poster.width() > poster.height(),
            "episode artwork became portrait"
        );
        assert!((poster.width() as f64 / poster.height() as f64 - 16.0 / 9.0).abs() < 0.01);
        view.inner
            .borrow_mut()
            .populate(&api, &movie, &view.play_state);
        narrow.allocate(window.width(), window.height(), -1, None);
        settle();
        allocate_artwork(&poster);
        assert!(
            poster.height() > poster.width(),
            "switching back to a movie retained the episode aspect ratio"
        );
        window.close();
    }
}

struct DetailInner {
    page: MediaPage,
    poster: AsyncImage,
    poster_layout: DetailPoster,
    title_label: gtk::Button,
    meta_label: gtk::Label,
    meta_second_label: gtk::Label,
    overview_label: gtk::Label,
    play_button: gtk::Button,
    resume_button: gtk::Button,
    watched_button: gtk::Button,
    spinner: gtk::Spinner,
    audio_box: gtk::Box,
    subtitle_box: gtk::Box,
    trickplay_label: gtk::Label,
    trickplay_strip: gtk::Box,
    season_label: gtk::Label,
    season_strip: gtk::Box,
    season_indicators: HashMap<String, WatchedIndicator>,
    season_scroller: gtk::ScrolledWindow,
    busy: Cell<bool>,
}

impl DetailInner {
    fn populate(&mut self, api: &Api, item: &BaseItemDto, play_state: &Rc<RefCell<PlayState>>) {
        self.poster_layout.set_item(item);
        self.page.set_item(api, item);
        let heading = if item.item_type() == "Episode" {
            item.series_name
                .clone()
                .unwrap_or_else(|| item_display_title(item))
        } else {
            item_display_title(item)
        };
        if self.title_label.label().as_deref() != Some(heading.as_str()) {
            self.title_label.set_label(&heading);
        }
        if let Some(label) = self.title_label.child().and_then(|child| child.downcast::<gtk::Label>().ok()) {
            label.set_wrap(true);
            label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            label.set_xalign(0.0);
            label.set_width_chars(1);
        }
        let mut metas = Vec::new();
        if item.item_type() == "Episode" {
            let episode = item.name.clone().unwrap_or_default();
            let number = crate::ui::card::episode_label(item);
            if !number.is_empty() || !episode.is_empty() {
                metas.push(format!("{number}  ·  {episode}"));
            }
        }
        if let Some(dur) = item.run_time_ticks {
            metas.push(crate::ui::format_duration(Some(dur)));
        }
        self.meta_label.set_text(&metas.join("  ·  "));
        self.overview_label
            .set_text(item.overview.as_deref().unwrap_or(""));

        {
            let mut ps = play_state.borrow_mut();
            ps.item_id = item.id.clone().unwrap_or_default();
            ps.item = Some(item.clone());
            ps.aid = None;
            ps.sid = None;
            ps.subtitle_off = false;
            ps.external_sub = None;
        }

        let mut metas_second = Vec::new();
        if let Some(date) = &item.premiere_date {
            metas_second.push(date.get(..10).unwrap_or(date).to_string());
        }
        if let Some(rating) = item.community_rating {
            metas_second.push(format!("★ {rating:.1}"));
        }
        if let Some(container) = &item.container {
            metas_second.push(container.to_uppercase());
        }
        self.meta_second_label.set_text(&metas_second.join("  ·  "));

        self.play_button.set_sensitive(true);
        let watched = item
            .user_data
            .as_ref()
            .and_then(|user_data| user_data.played)
            .unwrap_or(false);
        self.set_watched(watched);
        if let Some(indicator) = item
            .id
            .as_ref()
            .and_then(|id| self.season_indicators.get(id))
        {
            indicator.set_watched(watched);
        }
        let resume_ticks = item
            .user_data
            .as_ref()
            .and_then(|u| u.playback_position_ticks)
            .filter(|t| *t > 0)
            .filter(|_| {
                let played = item
                    .user_data
                    .as_ref()
                    .and_then(|u| u.played)
                    .unwrap_or(false);
                !played
            });
        match resume_ticks {
            Some(ticks) => {
                self.play_button.set_visible(false);
                set_play_button_content(
                    &self.resume_button,
                    &format!(
                        "Resume · {}",
                        crate::ui::card::format_playback_seconds(ticks as f64 / 10_000_000.0)
                    ),
                );
                self.resume_button.set_visible(true);
                play_state.borrow_mut().resume_ticks = Some(ticks);
            }
            None => {
                self.play_button.set_visible(true);
                self.resume_button.set_visible(false);
                play_state.borrow_mut().resume_ticks = None;
            }
        }

        let sources = item.media_sources.clone().unwrap_or_default();
        if let Some(stub) = sources.first() {
            self.populate_tracks(item, stub, play_state);
        }
        self.populate_trickplay(api, item);
    }

    fn populate_season(
        &mut self,
        api: &Api,
        current_id: &str,
        season_name: Option<&str>,
        mut episodes: Vec<BaseItemDto>,
        navigate: Option<Navigate>,
        play: Option<Play>,
    ) {
        episodes.sort_by_key(|episode| episode.index_number.unwrap_or(0));
        for child in crate::ui::children(&self.season_strip) {
            self.season_strip.remove(&child);
        }
        self.season_indicators.clear();
        if episodes.is_empty() {
            return;
        }
        let heading = season_name
            .filter(|name| !name.is_empty())
            .map(|name| format!("More from {name}"))
            .unwrap_or_else(|| "More from this season".to_string());
        self.season_label.set_text(&heading);
        self.season_label.set_visible(true);
        self.season_scroller.set_visible(true);
        for episode in episodes {
            let title = format!(
                "{}  ·  {}",
                crate::ui::card::episode_label(&episode),
                episode.name.as_deref().unwrap_or("Episode")
            );
            let card = crate::ui::card::build_landscape(
                api,
                &episode,
                &title,
                "",
                317,
                true,
                navigate.clone(),
                play.clone(),
            );
            if episode.id.as_deref() == Some(current_id) {
                card.widget.add_css_class("suggested-action");
            }
            if let Some(id) = episode.id {
                self.season_indicators.insert(id, card.watched);
            }
            self.season_strip.append(&card.widget);
        }
    }

    fn set_watched(&self, watched: bool) {
        self.watched_button.set_icon_name(if watched {
            "view-conceal-symbolic"
        } else {
            "view-reveal-symbolic"
        });
        self.watched_button.set_tooltip_text(Some(if watched {
            "Mark as unwatched"
        } else {
            "Mark as watched"
        }));
        self.watched_button.set_sensitive(true);
    }

    fn populate_tracks(
        &mut self,
        _item: &BaseItemDto,
        source: &MediaSourceInfo,
        play_state: &Rc<RefCell<PlayState>>,
    ) {
        self.audio_box.set_visible(false);
        self.subtitle_box.set_visible(false);
        for child in crate::ui::children(&self.audio_box) {
            self.audio_box.remove(&child);
        }
        for child in crate::ui::children(&self.subtitle_box) {
            self.subtitle_box.remove(&child);
        }
        let streams = source.media_streams.clone().unwrap_or_default();
        let audios: Vec<MediaStream> = streams
            .iter()
            .filter(|s| s.stream_type == "Audio")
            .cloned()
            .collect();
        let subs: Vec<MediaStream> = streams
            .iter()
            .filter(|s| s.stream_type == "Subtitle")
            .cloned()
            .collect();

        if !audios.is_empty() {
            self.audio_box.set_visible(true);
            let mut labels = Vec::new();
            let mut indices = Vec::new();
            let mut selected = None;
            for stream in audios {
                let idx = stream.index.unwrap_or(0);
                if idx < 0 {
                    continue;
                }
                labels.push(format!("{}  ·  {}", stream.display_label(), idx));
                indices.push(idx);
                if stream.is_default == Some(true) {
                    selected = Some(indices.len() - 1);
                }
            }
            if !labels.is_empty() {
                let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                let dropdown = gtk::DropDown::from_strings(&label_refs);
                dropdown.set_hexpand(true);
                dropdown.set_selected(selected.unwrap_or(0) as u32);
                let state = play_state.clone();
                dropdown.connect_selected_notify(move |dropdown| {
                    if let Some(index) = indices.get(dropdown.selected() as usize) {
                        state.borrow_mut().aid = Some(*index);
                    }
                });
                self.audio_box.append(&dropdown);
            }
        }

        if !subs.is_empty() {
            self.subtitle_box.set_visible(true);
            play_state.borrow_mut().subtitle_off = true;
            let mut labels = vec!["None".to_string()];
            let mut choices: Vec<(i64, Option<String>)> = vec![(-1, None)];
            for stream in subs {
                let idx = stream.index.unwrap_or(0);
                if idx < 0 {
                    continue;
                }
                labels.push(stream.display_label());
                let external = (stream.delivery_method.as_deref() == Some("External"))
                    .then(|| stream.delivery_url.clone())
                    .flatten();
                choices.push((idx, external));
            }
            let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let dropdown = gtk::DropDown::from_strings(&label_refs);
            dropdown.set_hexpand(true);
            let state = play_state.clone();
            dropdown.connect_selected_notify(move |dropdown| {
                let Some((index, external)) = choices.get(dropdown.selected() as usize) else {
                    return;
                };
                let mut state = state.borrow_mut();
                if *index < 0 {
                    state.sid = None;
                    state.subtitle_off = true;
                    state.external_sub = None;
                } else if let Some(url) = external {
                    state.sid = Some(*index);
                    state.subtitle_off = false;
                    state.external_sub = Some(url.clone());
                } else {
                    state.sid = Some(*index);
                    state.subtitle_off = false;
                    state.external_sub = None;
                }
            });
            self.subtitle_box.append(&dropdown);
        }
    }

    fn populate_trickplay(&mut self, api: &Api, item: &BaseItemDto) {
        self.trickplay_label.set_visible(false);
        for child in crate::ui::children(&self.trickplay_strip) {
            self.trickplay_strip.remove(&child);
        }

        let Some(trickplay) = &item.trickplay else {
            return;
        };
        let Some(source_id) = item
            .media_sources
            .as_ref()
            .and_then(|s| s.first())
            .and_then(|s| s.id.clone())
        else {
            return;
        };
        let Some(by_source) = trickplay.get(&source_id) else {
            return;
        };
        let widths: Vec<i64> = by_source.keys().filter_map(|k| k.parse().ok()).collect();
        if widths.is_empty() {
            return;
        }
        let width = widths
            .iter()
            .min_by_key(|w| (**w - 320).abs())
            .copied()
            .unwrap_or(320);
        let Some(info) = by_source.get(&width.to_string()) else {
            return;
        };
        let tile_count = info.tile_count.unwrap_or(0);
        if tile_count <= 0 {
            return;
        }
        let id = item.id.clone().unwrap_or_default();
        self.trickplay_label.set_visible(true);
        for index in 0..tile_count {
            let img = AsyncImage::new();
            img.picture.set_size_request(320, 180);
            img.picture.set_halign(gtk::Align::Start);
            let path =
                format!("/Videos/{id}/Trickplay/{width}/{index}.jpg?MediaSourceId={source_id}");
            img.load_path_image(api, &path);
            self.trickplay_strip.append(&img.picture);
        }
    }
}

pub struct DetailView {
    pub widget: gtk::Box,
    api: Api,
    page: MediaPage,
    inner: Rc<RefCell<DetailInner>>,
    play_state: Rc<RefCell<PlayState>>,
    on_error: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    open_item: Rc<RefCell<Option<Navigate>>>,
    play_item: Rc<RefCell<Option<Play>>>,
    autoplay: Rc<Cell<bool>>,
    play_whole_series: Rc<Cell<bool>>,
}

impl DetailView {
    pub fn new(api: Api) -> Self {
        let poster = AsyncImage::new();
        let poster_layout = DetailPoster::new(&poster.picture);
        let poster_frame = &poster_layout.frame;

        let title_label = gtk::Button::new();
        title_label.set_halign(gtk::Align::Fill);
        title_label.set_hexpand(true);
        title_label.set_has_frame(false);
        title_label.add_css_class("flat");
        title_label.add_css_class("title-1");
        title_label.add_css_class("heading");
        title_label.add_css_class("media-page-title");

        let meta_label = gtk::Label::new(None);
        meta_label.set_xalign(0.0);
        meta_label.set_wrap(true);
        meta_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        meta_label.add_css_class("dim-label");

        let meta_second_label = gtk::Label::new(None);
        meta_second_label.set_xalign(0.0);
        meta_second_label.set_wrap(true);
        meta_second_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        meta_second_label.add_css_class("dim-label");

        let overview_label = gtk::Label::new(None);
        overview_label.set_xalign(0.0);
        overview_label.set_wrap(true);
        overview_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        overview_label.set_halign(gtk::Align::Fill);
        overview_label.set_vexpand(false);

        let play_button = gtk::Button::new();
        set_play_button_content(&play_button, "Play");
        play_button.add_css_class("suggested-action");
        play_button.add_css_class("pill");
        play_button.set_halign(gtk::Align::Start);
        play_button.set_size_request(-1, 48);
        play_button.set_sensitive(false);

        let resume_button = gtk::Button::new();
        set_play_button_content(&resume_button, "Resume");
        resume_button.add_css_class("suggested-action");
        resume_button.add_css_class("pill");
        resume_button.set_halign(gtk::Align::Start);
        resume_button.set_size_request(-1, 48);
        resume_button.set_visible(false);

        let watched_button = gtk::Button::new();
        watched_button.add_css_class("circular");
        watched_button.set_halign(gtk::Align::Start);
        watched_button.set_size_request(48, 48);
        watched_button.set_sensitive(false);

        let spinner = gtk::Spinner::new();
        spinner.set_halign(gtk::Align::Start);

        let buttons = adw::WrapBox::new();
        buttons.set_child_spacing(8);
        buttons.set_line_spacing(8);
        buttons.append(&play_button);
        buttons.append(&resume_button);
        buttons.append(&watched_button);
        buttons.append(&spinner);

        let audio_label = section("Audio");
        let subtitle_label = section("Subtitles");
        let audio_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let subtitle_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        audio_box.set_visible(false);
        subtitle_box.set_visible(false);

        let info = gtk::Box::new(gtk::Orientation::Vertical, 10);
        info.set_vexpand(false);
        info.set_hexpand(true);
        info.set_valign(gtk::Align::Start);
        info.append(&title_label);
        info.append(&meta_label);
        info.append(&meta_second_label);
        info.append(&buttons);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 24);
        header.set_hexpand(true);
        header.append(poster_frame);
        header.append(&info);

        let tracks = gtk::Box::new(gtk::Orientation::Vertical, 6);
        tracks.append(&audio_label);
        tracks.append(&audio_box);
        tracks.append(&subtitle_label);
        tracks.append(&subtitle_box);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
        body.append(&section("About"));
        body.append(&overview_label);
        body.append(&tracks);

        let season_label = section("More from this season");
        season_label.set_visible(false);
        let season_strip = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        season_strip.set_margin_bottom(20);
        let season_scroller = gtk::ScrolledWindow::new();
        season_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        season_scroller.set_size_request(-1, 180);
        season_scroller.set_child(Some(&season_strip));
        season_scroller.set_visible(false);
        body.append(&season_label);
        body.append(&season_scroller);

        let trickplay_label = section("Preview");
        trickplay_label.set_visible(false);
        let trickplay_scroller = gtk::ScrolledWindow::new();
        trickplay_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        trickplay_scroller.set_halign(gtk::Align::Fill);
        let trickplay_strip = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        trickplay_scroller.set_child(Some(&trickplay_strip));

        body.append(&trickplay_label);
        body.append(&trickplay_scroller);
        let page = MediaPage::new(&header, &body, PageLayout::Illustrated(poster_layout.frame.clone()));

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.set_vexpand(true);
        outer.append(&page.widget);

        let inner = Rc::new(RefCell::new(DetailInner {
            page: page.clone(),
            poster: poster.clone(),
            poster_layout,
            title_label: title_label.clone(),
            meta_label: meta_label.clone(),
            meta_second_label: meta_second_label.clone(),
            overview_label: overview_label.clone(),
            play_button: play_button.clone(),
            resume_button: resume_button.clone(),
            watched_button: watched_button.clone(),
            spinner: spinner.clone(),
            audio_box: audio_box.clone(),
            subtitle_box: subtitle_box.clone(),
            trickplay_label: trickplay_label.clone(),
            trickplay_strip: trickplay_strip.clone(),
            season_label: season_label.clone(),
            season_strip: season_strip.clone(),
            season_indicators: HashMap::new(),
            season_scroller: season_scroller.clone(),
            busy: Cell::new(false),
        }));

        let play_state = Rc::new(RefCell::new(PlayState::default()));
        let on_error: Rc<RefCell<Option<Box<dyn Fn(String)>>>> = Rc::new(RefCell::new(None));
        let open_item: Rc<RefCell<Option<Navigate>>> = Rc::new(RefCell::new(None));
        let play_whole_series = Rc::new(Cell::new(false));

        {
            let title_button = inner.borrow().title_label.clone();
            let play_state = play_state.clone();
            let open_item = open_item.clone();
            title_button.connect_clicked(move |_| {
                let state = play_state.borrow();
                let Some(item) = state.item.as_ref() else {
                    return;
                };
                let (Some(series_id), Some(series_name), Some(navigate)) = (
                    item.series_id.clone(),
                    item.series_name.clone(),
                    open_item.borrow().clone(),
                ) else {
                    return;
                };
                navigate(series_id, series_name, "Series".to_string());
            });
        }

        {
            let api = api.clone();
            let inner = inner.clone();
            let ps = play_state.clone();
            let err = on_error.clone();
            let play_whole_series = play_whole_series.clone();
            play_button.connect_clicked(move |_| {
                trigger_play(
                    api.clone(),
                    inner.clone(),
                    ps.clone(),
                    err.clone(),
                    false,
                    play_whole_series.get(),
                );
            });
        }
        {
            let api = api.clone();
            let inner = inner.clone();
            let ps = play_state.clone();
            let err = on_error.clone();
            let play_whole_series = play_whole_series.clone();
            resume_button.connect_clicked(move |_| {
                trigger_play(
                    api.clone(),
                    inner.clone(),
                    ps.clone(),
                    err.clone(),
                    true,
                    play_whole_series.get(),
                );
            });
        }
        {
            let api = api.clone();
            let inner = inner.clone();
            let play_state = play_state.clone();
            let on_error = on_error.clone();
            watched_button.connect_clicked(move |button| {
                let (item_id, watched) = {
                    let state = play_state.borrow();
                    let watched = state
                        .item
                        .as_ref()
                        .and_then(|item| item.user_data.as_ref())
                        .and_then(|user_data| user_data.played)
                        .unwrap_or(false);
                    (state.item_id.clone(), watched)
                };
                if item_id.is_empty() {
                    return;
                }
                api.emit_local_content_changed();
                button.set_sensitive(false);
                let api_request = api.clone();
                let (tx, rx) = bounded(1);
                runtime().spawn(async move {
                    let result = async {
                        api_request.mark_watched(&item_id, !watched).await?;
                        api_request.item(&item_id, crate::api::FIELD_DETAIL).await
                    }
                    .await;
                    let _ = tx.send((item_id, result)).await;
                });
                let inner = inner.clone();
                let play_state = play_state.clone();
                let on_error = on_error.clone();
                let api = api.clone();
                glib::spawn_future_local(async move {
                    let Ok((item_id, result)) = rx.recv().await else {
                        return;
                    };
                    if play_state.borrow().item_id != item_id {
                        return;
                    }
                    match result {
                        Ok(item) => {
                            inner.borrow_mut().populate(&api, &item, &play_state);
                        }
                        Err(error) => {
                            inner.borrow().watched_button.set_sensitive(true);
                            if let Some(sink) = on_error.borrow_mut().as_mut() {
                                sink(format!("Could not sync watched state: {error:#}"));
                            }
                        }
                    }
                });
            });
        }

        DetailView {
            widget: outer,
            api,
            page,
            inner,
            play_state,
            on_error,
            open_item,
            play_item: Rc::new(RefCell::new(None)),
            autoplay: Rc::new(Cell::new(false)),
            play_whole_series,
        }
    }

    pub fn set_error_sink<F>(&self, f: F)
    where
        F: Fn(String) + 'static,
    {
        *self.on_error.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.open_item.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.play_item.borrow_mut() = Some(cb);
    }

    pub fn set_play_whole_series(&self, enabled: bool) {
        self.play_whole_series.set(enabled);
    }

    pub fn load(&self, item_id: &str, name: &str) {
        self.load_internal(item_id, name, false);
    }

    pub fn load_and_play(&self, item_id: &str, name: &str) {
        self.load_internal(item_id, name, true);
    }

    fn load_internal(&self, item_id: &str, name: &str, autoplay: bool) {
        let load = self.page.begin(&self.api, item_id);
        self.autoplay.set(autoplay);
        let inner = self.inner.clone();
        let preserve_episode_title = self
            .play_state
            .borrow()
            .item
            .as_ref()
            .is_some_and(|item| item.item_type() == "Episode");
        if !preserve_episode_title {
            inner.borrow_mut().title_label.set_label(name);
        }
        inner.borrow_mut().play_button.set_sensitive(false);
        inner.borrow_mut().watched_button.set_sensitive(false);
        inner.borrow_mut().spinner.start();

        let api = self.api.clone();
        let api_fetch = api.clone();
        let play_state = self.play_state.clone();
        let previous_season_id = play_state
            .borrow()
            .item
            .as_ref()
            .filter(|item| item.item_type() == "Episode")
            .and_then(|item| item.season_id.clone());
        if play_state.borrow().item_id != item_id {
            inner.borrow().poster.clear();
        }
        play_state.borrow_mut().item_id = item_id.to_string();
        if let Some(item) = load_detail_cache(&api, &item_id) {
            if let Ok(mut detail) = inner.try_borrow_mut() {
                detail.populate(&api, &item, &play_state);
                detail.spinner.stop();
                let tag = item.image_tag("Primary");
                let image_id = item.id.clone().unwrap_or_default();
                detail
                    .poster
                    .load_item_image(&api, &image_id, "Primary", tag, 480);
            }
        }
        let autoplay_flag = self.autoplay.clone();
        let on_error = self.on_error.clone();
        let open_item = self.open_item.borrow().clone();
        let play_item = self.play_item.borrow().clone();
        let play_whole_series = self.play_whole_series.clone();
        let item_id = item_id.to_string();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api_fetch.item(&item_id, crate::api::FIELD_DETAIL).await;
            let _ = tx.send(result).await;
        });

        glib::spawn_future_local(async move {
            loop {
                let result = rx.recv().await;
                if !load.is_current(&api) { return; }
                match result {
                    Ok(Ok(item)) => {
                        save_detail_cache(&api, &item);
                        let should_autoplay = if let Ok(mut b) = inner.try_borrow_mut() {
                            b.populate(&api, &item, &play_state);
                            b.spinner.stop();
                            let should_autoplay = autoplay_flag.replace(false);
                            let tag = item.image_tag("Primary");
                            let item_image_id = item.id.clone().unwrap_or_default();
                            b.poster
                                .load_item_image(&api, &item_image_id, "Primary", tag, 480);

                            if item.item_type() == "Episode"
                                && previous_season_id.as_deref() != item.season_id.as_deref()
                            {
                                let Some(series_id) = item.series_id.clone() else {
                                    break;
                                };
                                let Some(season_id) = item.season_id.clone() else {
                                    break;
                                };
                                let season_name = item.season_name.clone();
                                let current_id = item.id.clone().unwrap_or_default();
                                let shelf_api = api.clone();
                                let shelf_detail_api = api.clone();
                                let shelf_inner = inner.clone();
                                let shelf_navigate = open_item.clone();
                                let shelf_load = load.clone();
                                let (shelf_tx, shelf_rx) = bounded(1);
                                runtime().spawn(async move {
                                    let result =
                                        shelf_api.episodes(&series_id, Some(&season_id)).await;
                                    let _ = shelf_tx.send(result).await;
                                });
                                glib::spawn_future_local(async move {
                                    if let Ok(Ok(episodes)) = shelf_rx.recv().await {
                                        if !shelf_load.is_current(&shelf_detail_api) { return; }
                                        if let Ok(mut detail) = shelf_inner.try_borrow_mut() {
                                            detail.populate_season(
                                                &shelf_detail_api,
                                                &current_id,
                                                season_name.as_deref(),
                                                episodes,
                                                shelf_navigate,
                                                play_item,
                                            );
                                        }
                                    }
                                });
                            } else if item.item_type() != "Episode" {
                                b.season_indicators.clear();
                                b.season_label.set_visible(false);
                                b.season_scroller.set_visible(false);
                                for child in crate::ui::children(&b.season_strip) {
                                    b.season_strip.remove(&child);
                                }
                            }
                            should_autoplay
                        } else {
                            false
                        };
                        if should_autoplay {
                            trigger_play(
                                api.clone(),
                                inner.clone(),
                                play_state.clone(),
                                on_error.clone(),
                                false,
                                play_whole_series.get(),
                            );
                        }
                        break;
                    }
                    Ok(Err(e)) => {
                        if let Ok(b) = inner.try_borrow() {
                            b.spinner.stop();
                        }
                        eprintln!("detail load error: {e}");
                        break;
                    }
                    _ => {
                        if let Ok(b) = inner.try_borrow() {
                            b.spinner.stop();
                        }
                        break;
                    }
                }
            }
        });
    }
}

fn trigger_play(
    api: Api,
    inner: Rc<RefCell<DetailInner>>,
    play_state: Rc<RefCell<PlayState>>,
    on_error: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    resume: bool,
    play_whole_series: bool,
) {
    {
        let mut b = inner.borrow_mut();
        if b.busy.get() {
            return;
        }
        b.busy.set(true);
        b.play_button.set_sensitive(false);
        b.spinner.start();
    }

    let state = play_state.borrow();
    let item_id = state.item_id.clone();
    let resume_ticks = if resume { state.resume_ticks } else { None };
    let aid = state.aid;
    let sid = state.sid;
    let subtitle_off = state.subtitle_off;
    let external_sub = state.external_sub.clone();
    let item = state.item.clone();
    drop(state);

    let device_id = api.snapshot().device_id.clone();

    let (tx, rx) = bounded(1);
    runtime().spawn(async move {
        let result = async {
            let mut item = match item {
                Some(i) => i,
                None => api.item(&item_id, crate::api::FIELD_DETAIL).await?,
            };
            if item.trickplay.is_none() {
                item.trickplay = api
                    .item(&item_id, "Trickplay")
                    .await
                    .ok()
                    .and_then(|item| item.trickplay);
            }
            if item.item_type() == "Episode" {
                let series_id = item
                    .series_id
                    .as_deref()
                    .context("episode has no series ID")?;
                let season_id = item.season_id.as_deref();
                let current_id = item.id.as_deref().context("episode has no ID")?.to_string();
                let whole_series = play_whole_series;
                let mut episodes = if whole_series {
                    api.episodes_for_playback(series_id, None).await?
                } else {
                    let season_id = season_id.context("episode has no season ID")?;
                    api.episodes_for_playback(series_id, Some(season_id))
                        .await?
                };
                episodes.sort_by_key(|episode| {
                    if whole_series {
                        (
                            episode.parent_index_number.unwrap_or(i64::MAX),
                            episode.index_number.unwrap_or(i64::MAX),
                        )
                    } else {
                        (0, episode.index_number.unwrap_or(i64::MAX))
                    }
                });
                if let Some(current) = episodes
                    .iter_mut()
                    .find(|episode| episode.id.as_deref() == Some(&current_id))
                {
                    *current = item;
                } else {
                    episodes.push(item);
                    episodes.sort_by_key(|episode| {
                        if whole_series {
                            (
                                episode.parent_index_number.unwrap_or(i64::MAX),
                                episode.index_number.unwrap_or(i64::MAX),
                            )
                        } else {
                            (0, episode.index_number.unwrap_or(i64::MAX))
                        }
                    });
                }
                let start_index = episodes
                    .iter()
                    .position(|episode| episode.id.as_deref() == Some(&current_id))
                    .context("selected episode is missing from season")?;
                let entries = stream::iter(episodes.into_iter().enumerate())
                    .map(|(index, episode)| {
                        let api = api.clone();
                        let device_id = device_id.clone();
                        let external_sub = external_sub.clone();
                        async move {
                            prepare_playlist_entry(
                                &api,
                                episode,
                                aid,
                                sid,
                                subtitle_off,
                                (index == start_index && resume)
                                    .then_some(resume_ticks)
                                    .flatten(),
                                index == start_index && resume,
                                (index == start_index).then_some(external_sub).flatten(),
                                device_id,
                            )
                            .await
                        }
                    })
                    .buffered(4)
                    .try_collect::<Vec<_>>()
                    .await?;
                playback::play_playlist(&api, entries, start_index).await?;
            } else {
                let entry = prepare_playlist_entry(
                    &api,
                    item,
                    aid,
                    sid,
                    subtitle_off,
                    resume_ticks,
                    resume,
                    external_sub,
                    device_id,
                )
                .await?;
                playback::play(&api, entry.decision, entry.options).await?;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let _ = tx.send(result).await;
    });

    glib::spawn_future_local(async move {
        let res = loop {
            match rx.recv().await {
                Ok(r) => break r,
                Err(_) => break Err(anyhow::anyhow!("playback task ended")),
            }
        };
        if let Err(e) = &res {
            eprintln!("playback error: {e}");
            if let Some(sink) = on_error.borrow_mut().as_mut() {
                sink(format!("{e:#}"));
            }
        }
        if let Ok(mut b) = inner.try_borrow_mut() {
            b.busy.set(false);
            b.play_button.set_sensitive(true);
            b.spinner.stop();
        }
    });
}

async fn prepare_playlist_entry(
    api: &Api,
    item: BaseItemDto,
    aid: Option<i64>,
    sid: Option<i64>,
    subtitle_off: bool,
    resume_ticks: Option<i64>,
    use_negotiated_resume: bool,
    external_sub: Option<String>,
    device_id: String,
) -> anyhow::Result<playback::PlaylistEntry> {
    let decision = playback::negotiate(api, &item, aid, sid, subtitle_off).await?;
    let external_subtitles =
        external_subtitles(api, &decision.media_source, sid, external_sub.as_deref())?;
    let resume_ticks = if use_negotiated_resume {
        resume_ticks.or(decision.resumable_ticks)
    } else {
        None
    };
    let options = build_play_options(
        &item,
        decision.play_method.clone(),
        decision.media_source.id.clone().unwrap_or_default(),
        decision.play_session_id.clone(),
        resume_ticks,
        aid,
        sid,
        subtitle_off,
        external_subtitles,
        device_id,
        select_trickplay(&item, decision.media_source.id.as_deref()),
    );
    Ok(playback::PlaylistEntry { decision, options })
}

fn resolve_external_subtitle_url(api: &Api, url: &str) -> anyhow::Result<String> {
    api.sanitize_server_url(url)
}

fn external_subtitles(
    api: &Api,
    source: &MediaSourceInfo,
    selected_index: Option<i64>,
    fallback: Option<&str>,
) -> anyhow::Result<Vec<playback::ExternalSubtitle>> {
    let mut subtitles = source
        .media_streams
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|stream| {
            stream.stream_type == "Subtitle"
                && (stream.delivery_method.as_deref() == Some("External")
                    || stream.is_external == Some(true))
        })
        .filter_map(|stream| {
            stream.delivery_url.as_ref().map(|url| {
                Ok(playback::ExternalSubtitle {
                    url: resolve_external_subtitle_url(api, url)?,
                    title: stream.display_label(),
                    selected: stream.index == selected_index,
                })
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if !subtitles.iter().any(|subtitle| subtitle.selected) {
        if let Some(url) = fallback {
            subtitles.push(playback::ExternalSubtitle {
                url: resolve_external_subtitle_url(api, url)?,
                title: "Subtitle".to_string(),
                selected: true,
            });
        }
    }
    Ok(subtitles)
}

fn build_play_options(
    item: &BaseItemDto,
    play_method: String,
    media_source_id: String,
    play_session_id: Option<String>,
    resume_ticks: Option<i64>,
    aid: Option<i64>,
    sid: Option<i64>,
    subtitle_off: bool,
    external_subtitles: Vec<playback::ExternalSubtitle>,
    device_id: String,
    trickplay: Option<TrickplayInfo>,
) -> playback::PlayOptions {
    playback::PlayOptions {
        item_id: item.id.clone().unwrap_or_default(),
        item_name: item.name.clone().unwrap_or_default(),
        media_source_id,
        title: item_display_title(item),
        aid,
        sid,
        subtitle_off,
        external_subtitles,
        resume_ticks,
        run_time_ticks: item.run_time_ticks,
        is_tv: item.item_type() == "Episode",
        series_name: item.series_name.clone(),
        season_name: item.season_name.clone(),
        container: item.container.clone(),
        play_method,
        play_session_id,
        device_id,
        trickplay,
    }
}

fn select_trickplay(item: &BaseItemDto, media_source_id: Option<&str>) -> Option<TrickplayInfo> {
    let by_width = item.trickplay.as_ref()?.get(media_source_id?)?;
    let width = by_width
        .keys()
        .filter_map(|width| width.parse::<i64>().ok())
        .min_by_key(|width| (width - 320).abs())?;
    by_width
        .get(&width.to_string())
        .filter(|info| {
            info.width.unwrap_or(0) > 0
                && info.height.unwrap_or(0) > 0
                && info.interval.unwrap_or(0) > 0
                && info.tile_width.unwrap_or(0) > 0
                && info.tile_height.unwrap_or(0) > 0
                && (info.thumbnail_count.unwrap_or(0) > 0 || info.tile_count.unwrap_or(0) > 0)
        })
        .cloned()
}

fn section(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.add_css_class("title-3");
    label.add_css_class("heading");
    label.set_margin_top(8);
    label
}

fn item_display_title(item: &BaseItemDto) -> String {
    if item.item_type() == "Episode" {
        let series = item.series_name.clone().unwrap_or_default();
        let ep = crate::ui::card::episode_label(item);
        let name = item.name.clone().unwrap_or_default();
        if series.is_empty() {
            format!("{ep}  ·  {name}")
        } else {
            format!("{series}  ·  {ep}  ·  {name}")
        }
    } else {
        item.name.clone().unwrap_or_default()
    }
}

fn detail_cache_path(api: &Api, item_id: &str) -> std::path::PathBuf {
    let session = api.snapshot();
    cache_dir().join("details").join(format!(
        "{}.json",
        cache_key(&[
            &session.base_url,
            session.user_id.as_deref().unwrap_or_default(),
            item_id,
        ])
    ))
}

fn load_detail_cache(api: &Api, item_id: &str) -> Option<BaseItemDto> {
    serde_json::from_slice(&std::fs::read(detail_cache_path(api, item_id)).ok()?).ok()
}

fn save_detail_cache(api: &Api, item: &BaseItemDto) {
    let Some(item_id) = item.id.as_deref().filter(|id| !id.is_empty()) else {
        return;
    };
    let path = detail_cache_path(api, item_id);
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_ok() {
        if let Ok(bytes) = serde_json::to_vec(item) {
            let _ = std::fs::write(path, bytes);
            enforce_cache_limit(StoredConfig::load().cache_size_mb);
        }
    }
}

pub async fn refresh_cached_details(api: &Api) {
    let Ok(entries) = std::fs::read_dir(cache_dir().join("details")) else {
        return;
    };
    let item_ids = entries
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<BaseItemDto>(&bytes).ok())
        .filter_map(|item| item.id)
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    for item_id in item_ids {
        if let Ok(item) = api.item(&item_id, crate::api::FIELD_DETAIL).await {
            save_detail_cache(api, &item);
        }
    }
}

#[cfg(test)]
mod url_contract_tests {
    use super::{external_subtitles, resolve_external_subtitle_url};
    use crate::api::models::{MediaSourceInfo, MediaStream};
    use crate::api::{Api, Client};

    fn resolve(base: &str, path: &str) -> anyhow::Result<String> {
        let (api, _) = Api::new(Client::new(base, "test-device".into()));
        resolve_external_subtitle_url(&api, path)
    }

    #[test]
    fn accepts_same_origin_and_preserves_query() {
        let url = "https://media.test/subtitles/1.vtt?format=vtt";
        assert_eq!(resolve("https://media.test", url).unwrap(), url);
    }

    #[test]
    fn resolves_relative_subtitle_under_server_prefix() {
        assert_eq!(
            resolve("https://media.test/jellyfin", "Videos/1/sub.vtt").unwrap(),
            "https://media.test/jellyfin/Videos/1/sub.vtt"
        );
    }

    #[test]
    fn uses_the_negotiated_external_subtitle_delivery_url() {
        let source = MediaSourceInfo {
            media_streams: Some(vec![
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: Some(7),
                    is_external: Some(true),
                    delivery_method: Some("External".into()),
                    delivery_url: Some("/Videos/item/Subtitles/7/Stream.vtt".into()),
                    ..Default::default()
                },
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: Some(8),
                    is_external: Some(true),
                    delivery_method: Some("External".into()),
                    delivery_url: Some("/Videos/item/Subtitles/8/Stream.vtt".into()),
                    display_title: Some("French SDH".into()),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let (api, _) = Api::new(Client::new("https://media.test", "test-device".into()));
        let subtitles = external_subtitles(&api, &source, Some(7), None).unwrap();
        assert_eq!(subtitles.len(), 2);
        assert_eq!(subtitles[0].title, "Track");
        assert!(subtitles[0].selected);
        assert_eq!(
            subtitles[0].url,
            "https://media.test/Videos/item/Subtitles/7/Stream.vtt"
        );
        assert_eq!(subtitles[1].title, "French SDH");
        assert!(!subtitles[1].selected);
    }

    #[test]
    fn accepts_explicit_default_https_port() {
        assert!(resolve("https://media.test", "https://media.test:443/sub.vtt").is_ok());
    }

    #[test]
    fn rejects_lookalike_hostname() {
        assert!(resolve(
            "https://media.test",
            "https://media.test.attacker.test/sub.vtt"
        )
        .is_err());
    }

    #[test]
    fn rejects_different_port() {
        assert!(resolve("https://media.test", "https://media.test:8443/sub.vtt").is_err());
    }

    #[test]
    fn rejects_userinfo_origin_confusion() {
        assert!(resolve(
            "https://media.test",
            "https://media.test@attacker.test/sub.vtt"
        )
        .is_err());
    }

    #[test]
    fn rejects_cross_origin_scheme_relative_url() {
        assert!(resolve("https://media.test", "//attacker.test/sub.vtt").is_err());
    }

    #[test]
    fn rejects_https_downgrade() {
        assert!(resolve("https://media.test", "http://media.test/sub.vtt").is_err());
    }

    #[test]
    fn never_forwards_token_query_parameters() {
        for key in ["api_key", "ApiKey", "AccessToken"] {
            let result = resolve(
                "https://media.test",
                &format!("https://media.test/sub.vtt?{key}=fixture-secret&format=vtt"),
            );
            match result {
                Ok(url) => {
                    assert!(!url.contains("fixture-secret"));
                    assert!(url.contains("format=vtt"));
                }
                Err(error) => assert!(!format!("{error:#}").contains("fixture-secret")),
            }
        }
    }
}
