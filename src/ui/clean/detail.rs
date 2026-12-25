use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;

use super::media_page::{
    meta_chip, meta_chip_badge, meta_chip_rating, meta_separator, ArtworkFrame, MediaPage,
    PageLayout,
};
use crate::api::models::{
    BaseItemDto, MediaSourceInfo, MediaStream, UserDataChangeItem, UserDataDto,
};
use crate::api::Api;
use crate::playback::{self, PlaybackManager, PlaybackRequest, TrackPreferences};
use crate::ui::async_image::AsyncImage;
use crate::ui::cache::{self, CacheScope};
use crate::ui::detail::{
    find_user_data_update, persist_detail_cache, sync_season_indicators, trickplay_manifest_key,
    DetailSeed, TrickplayKey,
};
use crate::ui::media::{rounded_image_frame, WatchedIndicator};
use crate::ui::style;
use crate::ui::{runtime, set_play_button_content, Navigate, Play};

type ErrorCallback = Rc<dyn Fn(String)>;
type ErrorSink = Rc<RefCell<Option<ErrorCallback>>>;
type InnerWeak = Weak<RefCell<DetailInner>>;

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

struct TrickplayTile {
    index: i64,
    image: AsyncImage,
    path: String,
    loaded: bool,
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
        for (frame, mut width, max_height, min_width) in if episode {
            [(&self.wide, 400, 360.0, 300), (&self.narrow, 320, 270.0, 0)]
        } else {
            [(&self.wide, 240, 360.0, 240), (&self.narrow, 180, 270.0, 0)]
        } {
            if !episode {
                width = width.min((max_height * ratio).round().max(1.0) as i32);
            }
            frame.set_shape(width, ratio);
            frame.set_min_width(min_width.min(width));
        }
    }
}

struct DetailInner {
    page: MediaPage,
    poster: AsyncImage,
    poster_layout: DetailPoster,
    series_breadcrumb: gtk::Button,
    breadcrumb_label: gtk::Label,
    kicker_label: gtk::Label,
    title_label: gtk::Label,
    meta_chips: adw::WrapBox,
    about_section: gtk::Box,
    overview_label: gtk::Label,
    play_button: gtk::Button,
    resume_button: gtk::Button,
    restart_button: gtk::Button,
    watched_button: gtk::Button,
    spinner: gtk::Spinner,
    tracks_section: gtk::Box,
    audio_card: gtk::Box,
    audio_box: gtk::Box,
    subtitle_card: gtk::Box,
    subtitle_box: gtk::Box,
    tracks_source: Option<MediaSourceInfo>,
    trickplay_label: gtk::Label,
    trickplay_scroller: gtk::ScrolledWindow,
    trickplay_strip: gtk::Box,
    trickplay_tiles: Rc<RefCell<Vec<TrickplayTile>>>,
    trickplay_key: Option<TrickplayKey>,
    season_label: gtk::Label,
    season_strip: gtk::Box,
    season_cards: HashMap<String, gtk::Box>,
    season_indicators: HashMap<String, WatchedIndicator>,
    season_scroller: gtk::ScrolledWindow,
    loaded_season_id: Option<String>,
    busy: Cell<bool>,
}

impl DetailInner {
    fn populate(&mut self, api: &Api, item: &BaseItemDto, play_state: &Rc<RefCell<PlayState>>) {
        self.poster_layout.set_item(item);
        self.page.set_item(api, item);

        let is_episode = item.item_type() == "Episode";
        if is_episode {
            let series_name = item.series_name.as_deref().unwrap_or("").trim();
            let season_name = item.season_name.as_deref().unwrap_or("").trim();
            let crumb = match (series_name.is_empty(), season_name.is_empty()) {
                (false, false) => format!("{series_name}  ·  {season_name}"),
                (false, true) => series_name.to_string(),
                _ => String::new(),
            };
            self.breadcrumb_label.set_text(&crumb);
            self.series_breadcrumb
                .set_visible(!crumb.is_empty() && item.series_id.is_some());

            let kicker = match (item.parent_index_number, item.index_number) {
                (Some(s), Some(e)) => format!("SEASON {s}  ·  EPISODE {e}"),
                (None, Some(e)) => format!("EPISODE {e}"),
                (Some(s), None) => format!("SEASON {s}"),
                (None, None) => String::new(),
            };
            self.kicker_label.set_text(&kicker);
            self.kicker_label.set_visible(!kicker.is_empty());

            let episode_title = item
                .name
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| playback::item_display_title(item));
            self.title_label.set_text(&episode_title);
        } else {
            self.series_breadcrumb.set_visible(false);
            self.kicker_label.set_visible(false);
            self.title_label
                .set_text(&playback::item_display_title(item));
        }

        self.populate_meta_chips(item);

        let overview = item.overview.as_deref().unwrap_or("").trim();
        self.overview_label.set_text(overview);
        self.about_section.set_visible(!overview.is_empty());

        {
            let mut ps = play_state.borrow_mut();
            let incoming_id = item.id.clone().unwrap_or_default();
            let switched_item = ps.item_id != incoming_id;
            ps.item_id = incoming_id;
            ps.item = Some(item.clone());
            if switched_item {
                ps.aid = None;
                ps.sid = None;
                ps.subtitle_off = false;
                ps.external_sub = None;
                self.tracks_source = None;
            }
        }

        self.play_button.set_sensitive(true);
        self.resume_button.set_sensitive(true);
        self.restart_button.set_sensitive(true);
        let watched = item
            .user_data
            .as_ref()
            .and_then(|user_data| user_data.played)
            .unwrap_or(false);
        self.set_watched(watched);
        if let Some(id) = item.id.as_deref() {
            if let Some(indicator) = self.season_indicators.get(id) {
                indicator.set_watched(watched);
            }
            self.highlight_season_card(id);
        }
        let resume_ticks = item
            .user_data
            .as_ref()
            .and_then(|u| u.playback_position_ticks)
            .filter(|t| *t > 0)
            .filter(|_| !watched);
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
                self.restart_button.set_visible(true);
                play_state.borrow_mut().resume_ticks = Some(ticks);
            }
            None => {
                self.play_button.set_visible(true);
                self.resume_button.set_visible(false);
                self.restart_button.set_visible(false);
                play_state.borrow_mut().resume_ticks = None;
            }
        }

        let sources = item.media_sources.clone().unwrap_or_default();
        if let Some(stub) = sources.first() {
            self.populate_tracks(item, stub, play_state);
        } else {
            self.tracks_source = None;
            self.tracks_section.set_visible(false);
        }
        self.populate_trickplay(api, item);
    }

    fn apply_user_data_to_current(
        &mut self,
        api: &Api,
        user_data: &UserDataDto,
        play_state: &Rc<RefCell<PlayState>>,
    ) {
        let updated = {
            let mut state = play_state.borrow_mut();
            let Some(item) = state.item.as_mut() else {
                self.set_watched(user_data.played.unwrap_or(false));
                return;
            };
            item.user_data = Some(user_data.clone());
            item.clone()
        };
        self.populate(api, &updated, play_state);
        persist_detail_cache(api, &updated);
    }

    fn apply_user_data_updates(
        &mut self,
        api: &Api,
        updates: &[UserDataChangeItem],
        play_state: &Rc<RefCell<PlayState>>,
    ) {
        let current_id = play_state.borrow().item_id.clone();
        if let Some(ud) = find_user_data_update(updates, &current_id) {
            self.apply_user_data_to_current(api, ud, play_state);
        }
        sync_season_indicators(&self.season_indicators, updates);
    }

    fn populate_meta_chips(&self, item: &BaseItemDto) {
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

        if let Some(date) = &item.premiere_date {
            let display = if item.item_type() == "Episode" {
                date.get(..10).unwrap_or(date)
            } else {
                date.get(..4).unwrap_or(date)
            };
            if !display.is_empty() {
                push_item(&meta_chip(display), true);
            }
        } else if let Some(year) = item.production_year {
            push_item(&meta_chip(&year.to_string()), true);
        }
        if let Some(dur) = item.run_time_ticks.filter(|t| *t > 0) {
            let text = crate::ui::format_duration(Some(dur));
            if !text.is_empty() {
                push_item(&meta_chip(&text), true);
            }
        }
        if let Some(rating) = item.community_rating {
            push_item(&meta_chip_rating(rating), true);
        }
        if let Some(genres) = &item.genres {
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
        if let Some(official) = item.official_rating.as_deref().filter(|r| !r.is_empty()) {
            push_item(&meta_chip_badge(official), false);
        }
        if let Some(res) = video_quality_badge(item) {
            push_item(&meta_chip_badge(&res), false);
        }
        if let Some(container) = item.container.as_deref().filter(|c| !c.is_empty()) {
            push_item(&meta_chip_badge(&container.to_uppercase()), false);
        }
        self.meta_chips.set_visible(count > 0);
    }

    fn highlight_season_card(&self, current_id: &str) {
        for (id, widget) in &self.season_cards {
            if id == current_id {
                widget.add_css_class("current-episode-card");
            } else {
                widget.remove_css_class("current-episode-card");
            }
        }
    }

    fn clear_season_shelf(&mut self) {
        self.season_cards.clear();
        self.season_indicators.clear();
        self.loaded_season_id = None;
        self.season_label.set_visible(false);
        self.season_scroller.set_visible(false);
        for child in crate::ui::children(&self.season_strip) {
            self.season_strip.remove(&child);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn populate_season(
        &mut self,
        api: &Api,
        season_id: &str,
        current_id: &str,
        season_name: Option<&str>,
        mut episodes: Vec<BaseItemDto>,
        navigate: Option<Navigate>,
        play: Option<Play>,
    ) {
        episodes.sort_by_key(|episode| episode.index_number.unwrap_or(0));
        self.clear_season_shelf();
        self.loaded_season_id = Some(season_id.to_string());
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
            let ep_label = crate::ui::card::episode_label(&episode);
            let ep_name = episode.name.as_deref().unwrap_or("Episode");
            let subtitle = episode
                .run_time_ticks
                .filter(|t| *t > 0)
                .map(|t| format!("{ep_label}  ·  {}", crate::ui::format_duration(Some(t))))
                .unwrap_or(ep_label);
            let card = crate::ui::card::build_landscape(
                api,
                &episode,
                ep_name,
                &subtitle,
                288,
                true,
                navigate.clone(),
                play.clone(),
            );
            card.widget.add_css_class("season-shelf-card");
            if episode.id.as_deref() == Some(current_id) {
                card.widget.add_css_class("current-episode-card");
            }
            if let Some(id) = episode.id {
                self.season_cards.insert(id.clone(), card.widget.clone());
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
        if watched {
            self.watched_button.add_css_class("media-watched-active");
        } else {
            self.watched_button.remove_css_class("media-watched-active");
        }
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
        if self.tracks_source.as_ref() == Some(source) {
            return;
        }
        self.tracks_source = Some(source.clone());
        {
            let mut ps = play_state.borrow_mut();
            ps.aid = None;
            ps.sid = None;
            ps.subtitle_off = false;
            ps.external_sub = None;
        }
        self.audio_card.set_visible(false);
        self.subtitle_card.set_visible(false);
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

        let mut has_audio = false;
        if !audios.is_empty() {
            let mut labels = Vec::new();
            let mut indices = Vec::new();
            let mut selected = None;
            for stream in audios {
                let idx = stream.index.unwrap_or(0);
                if idx < 0 {
                    continue;
                }
                labels.push(stream.display_label());
                indices.push(idx);
                if stream.is_default == Some(true) {
                    selected = Some(indices.len() - 1);
                }
            }
            if !labels.is_empty() {
                has_audio = true;
                self.audio_card.set_visible(true);
                let dropdown = track_dropdown(&labels, selected.unwrap_or(0) as u32);
                let state = play_state.clone();
                dropdown.connect_selected_notify(move |dropdown| {
                    if let Some(index) = indices.get(dropdown.selected() as usize) {
                        state.borrow_mut().aid = Some(*index);
                    }
                });
                self.audio_box.append(&dropdown);
            }
        }

        let mut has_subs = false;
        if !subs.is_empty() {
            has_subs = true;
            self.subtitle_card.set_visible(true);
            play_state.borrow_mut().subtitle_off = true;
            let mut labels = vec!["Off".to_string()];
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
            let dropdown = track_dropdown(&labels, 0);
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
        self.tracks_section.set_visible(has_audio || has_subs);
    }

    fn clear_trickplay(&mut self) {
        self.trickplay_key = None;
        self.trickplay_label.set_visible(false);
        self.trickplay_scroller.set_visible(false);
        self.trickplay_tiles.borrow_mut().clear();
        for child in crate::ui::children(&self.trickplay_strip) {
            self.trickplay_strip.remove(&child);
        }
    }

    fn populate_trickplay(&mut self, api: &Api, item: &BaseItemDto) {
        let next_key = trickplay_manifest_key(item);
        if self.trickplay_key == next_key {
            return;
        }
        self.clear_trickplay();
        self.trickplay_key = next_key.clone();

        let Some((id, source_id, width, tile_count)) = next_key else {
            return;
        };
        self.trickplay_label.set_visible(true);
        self.trickplay_scroller.set_visible(true);
        {
            let mut tiles = self.trickplay_tiles.borrow_mut();
            for index in 0..tile_count {
                let img = AsyncImage::new();
                let frame = rounded_image_frame(&img.picture, 288, 162);
                frame.add_css_class("trickplay-tile");
                let path =
                    format!("/Videos/{id}/Trickplay/{width}/{index}.jpg?MediaSourceId={source_id}");
                self.trickplay_strip.append(&frame);
                tiles.push(TrickplayTile {
                    index,
                    image: img,
                    path,
                    loaded: false,
                });
            }
        }
        load_visible_trickplay_tiles(
            api,
            &self.trickplay_scroller.hadjustment(),
            &self.trickplay_tiles,
        );
    }
}

fn load_visible_trickplay_tiles(
    api: &Api,
    adjustment: &gtk::Adjustment,
    tiles: &Rc<RefCell<Vec<TrickplayTile>>>,
) {
    let page_size = adjustment.page_size();
    let max_x = if page_size > 0.0 {
        adjustment.value() + page_size + 320.0
    } else {
        // Before first layout, pre-fetch only the leading tiles visible on open.
        3.0 * 324.0
    };
    let mut tiles = tiles.borrow_mut();
    for tile in tiles.iter_mut() {
        if tile.loaded {
            continue;
        }
        let tile_x = tile.index as f64 * 324.0;
        if tile_x <= max_x {
            tile.loaded = true;
            tile.image.load_path_image(api, &tile.path);
        }
    }
}

pub struct DetailView {
    pub widget: gtk::Box,
    api: Api,
    playback: PlaybackManager,
    page: MediaPage,
    inner: Rc<RefCell<DetailInner>>,
    play_state: Rc<RefCell<PlayState>>,
    on_error: ErrorSink,
    open_item: Rc<RefCell<Option<Navigate>>>,
    play_item: Rc<RefCell<Option<Play>>>,
    autoplay: Rc<Cell<bool>>,
    play_whole_series: Rc<Cell<bool>>,
}

struct HeaderWidgets {
    header: gtk::Box,
    poster: AsyncImage,
    poster_layout: DetailPoster,
    series_breadcrumb: gtk::Button,
    breadcrumb_label: gtk::Label,
    kicker_label: gtk::Label,
    title_label: gtk::Label,
    meta_chips: adw::WrapBox,
    play_button: gtk::Button,
    resume_button: gtk::Button,
    restart_button: gtk::Button,
    watched_button: gtk::Button,
    spinner: gtk::Spinner,
}

struct BodyWidgets {
    body: gtk::Box,
    about_section: gtk::Box,
    overview_label: gtk::Label,
    tracks_section: gtk::Box,
    track_grid: gtk::Box,
    audio_card: gtk::Box,
    audio_box: gtk::Box,
    subtitle_card: gtk::Box,
    subtitle_box: gtk::Box,
    season_label: gtk::Label,
    season_strip: gtk::Box,
    season_scroller: gtk::ScrolledWindow,
    trickplay_label: gtk::Label,
    trickplay_scroller: gtk::ScrolledWindow,
    trickplay_strip: gtk::Box,
}

impl DetailView {
    pub fn new(api: Api, playback: PlaybackManager) -> Self {
        style::ensure_registered();
        let header_widgets = build_detail_header();
        let body_widgets = build_detail_body();
        let page = MediaPage::new(
            &header_widgets.header,
            &body_widgets.body,
            PageLayout::Illustrated(header_widgets.poster_layout.frame.clone()),
        );
        {
            let track_grid = body_widgets.track_grid.clone();
            page.connect_compact(move |compact| {
                track_grid.set_orientation(if compact {
                    gtk::Orientation::Vertical
                } else {
                    gtk::Orientation::Horizontal
                });
                track_grid.set_homogeneous(!compact);
            });
        }

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.set_vexpand(true);
        outer.append(&page.widget);

        let trickplay_tiles = Rc::new(RefCell::new(Vec::new()));
        {
            let api = api.clone();
            let tiles = trickplay_tiles.clone();
            let hadj = body_widgets.trickplay_scroller.hadjustment();
            let api_changed = api.clone();
            let tiles_changed = tiles.clone();
            hadj.connect_value_changed(move |adj| {
                load_visible_trickplay_tiles(&api, adj, &tiles);
            });
            body_widgets
                .trickplay_scroller
                .hadjustment()
                .connect_changed(move |adj| {
                    load_visible_trickplay_tiles(&api_changed, adj, &tiles_changed);
                });
        }

        let inner = Rc::new(RefCell::new(DetailInner {
            page: page.clone(),
            poster: header_widgets.poster,
            poster_layout: header_widgets.poster_layout,
            series_breadcrumb: header_widgets.series_breadcrumb,
            breadcrumb_label: header_widgets.breadcrumb_label,
            kicker_label: header_widgets.kicker_label,
            title_label: header_widgets.title_label,
            meta_chips: header_widgets.meta_chips,
            about_section: body_widgets.about_section,
            overview_label: body_widgets.overview_label,
            play_button: header_widgets.play_button,
            resume_button: header_widgets.resume_button,
            restart_button: header_widgets.restart_button,
            watched_button: header_widgets.watched_button,
            spinner: header_widgets.spinner,
            tracks_section: body_widgets.tracks_section,
            audio_card: body_widgets.audio_card,
            audio_box: body_widgets.audio_box,
            subtitle_card: body_widgets.subtitle_card,
            subtitle_box: body_widgets.subtitle_box,
            tracks_source: None,
            trickplay_label: body_widgets.trickplay_label,
            trickplay_scroller: body_widgets.trickplay_scroller,
            trickplay_strip: body_widgets.trickplay_strip,
            trickplay_tiles,
            trickplay_key: None,
            season_label: body_widgets.season_label,
            season_strip: body_widgets.season_strip,
            season_cards: HashMap::new(),
            season_indicators: HashMap::new(),
            season_scroller: body_widgets.season_scroller,
            loaded_season_id: None,
            busy: Cell::new(false),
        }));

        let play_state = Rc::new(RefCell::new(PlayState::default()));
        let on_error: ErrorSink = Rc::new(RefCell::new(None));
        let open_item: Rc<RefCell<Option<Navigate>>> = Rc::new(RefCell::new(None));
        let play_whole_series = Rc::new(Cell::new(false));

        wire_detail_actions(
            &api,
            &playback,
            &inner,
            &play_state,
            &on_error,
            &open_item,
            &play_whole_series,
        );

        DetailView {
            widget: outer,
            api,
            playback,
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
        *self.on_error.borrow_mut() = Some(Rc::new(f));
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
        self.load_internal(item_id, name, false, DetailSeed::default());
    }

    pub fn load_and_play(&self, item_id: &str, name: &str) {
        self.load_internal(item_id, name, true, DetailSeed::default());
    }

    pub(crate) fn load_with_seed(
        &self,
        item_id: &str,
        name: &str,
        autoplay: bool,
        seed: DetailSeed,
    ) {
        self.load_internal(item_id, name, autoplay, seed);
    }

    pub fn apply_user_data_updates(&self, updates: &[UserDataChangeItem]) {
        self.inner
            .borrow_mut()
            .apply_user_data_updates(&self.api, updates, &self.play_state);
    }

    fn load_internal(&self, item_id: &str, name: &str, autoplay: bool, seed: DetailSeed) {
        let load = self.page.begin(&self.api, item_id);
        self.autoplay.set(autoplay);
        let preserve_episode_title = self
            .play_state
            .borrow()
            .item
            .as_ref()
            .is_some_and(|item| item.item_type() == "Episode");
        let same_item = self.play_state.borrow().item_id == item_id;
        self.play_state.borrow_mut().item_id = item_id.to_string();

        let open_item = self.open_item.borrow().clone();
        let play_item = self.play_item.borrow().clone();

        {
            let mut b = self.inner.borrow_mut();
            if !preserve_episode_title && !same_item {
                b.title_label.set_text(name);
            }
            if !same_item {
                b.poster.clear();
                b.clear_trickplay();
                b.tracks_source = None;
                b.play_button.set_sensitive(false);
                b.resume_button.set_sensitive(false);
                b.restart_button.set_sensitive(false);
                b.watched_button.set_sensitive(false);
            }
            b.spinner.start();

            if let Some((season_id, season_name, episodes)) = seed.season {
                if b.loaded_season_id.as_deref() != Some(season_id.as_str()) {
                    b.populate_season(
                        &self.api,
                        &season_id,
                        item_id,
                        season_name.as_deref(),
                        episodes,
                        open_item.clone(),
                        play_item.clone(),
                    );
                }
            }
            if let Some(seed_item) = seed.item {
                if !same_item {
                    b.populate(&self.api, &seed_item, &self.play_state);
                    let id = seed_item.id.clone().unwrap_or_default();
                    b.poster.load_item_image(
                        &self.api,
                        &id,
                        "Primary",
                        seed_item.image_tag("Primary"),
                        480,
                    );
                }
            }
        }

        let network_done = Rc::new(Cell::new(false));
        spawn_detail_cache_load(
            &self.api,
            item_id,
            &self.inner,
            &self.play_state,
            &load,
            &network_done,
        );

        let api = self.api.clone();
        let api_fetch = api.clone();
        let inner_weak = Rc::downgrade(&self.inner);
        let play_state = self.play_state.clone();
        let autoplay_flag = self.autoplay.clone();
        let on_error = self.on_error.clone();
        let play_whole_series = self.play_whole_series.clone();
        let playback = self.playback.clone();
        let item_id = item_id.to_string();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = api_fetch.item(&item_id, crate::api::FIELD_DETAIL).await;
            let _ = tx.send(result).await;
        });

        glib::spawn_future_local(async move {
            let result = rx.recv().await;
            if !load.is_current(&api) {
                return;
            }
            network_done.set(true);
            let Some(inner_rc) = inner_weak.upgrade() else {
                return;
            };
            match result {
                Ok(Ok(item)) => {
                    let unchanged = play_state.borrow().item.as_ref() == Some(&item);
                    if !unchanged {
                        persist_detail_cache(&api, &item);
                    }

                    let should_autoplay = {
                        let mut b = inner_rc.borrow_mut();
                        if !unchanged {
                            b.populate(&api, &item, &play_state);
                            let tag = item.image_tag("Primary");
                            let item_image_id = item.id.clone().unwrap_or_default();
                            b.poster
                                .load_item_image(&api, &item_image_id, "Primary", tag, 480);
                        }
                        b.spinner.stop();

                        if item.item_type() == "Episode"
                            && b.loaded_season_id.as_deref() != item.season_id.as_deref()
                        {
                            load_episode_season_shelf(
                                &api,
                                &item,
                                &inner_weak,
                                open_item,
                                play_item,
                                &load,
                            );
                        } else if item.item_type() != "Episode" {
                            b.clear_season_shelf();
                        }
                        autoplay_flag.replace(false)
                    };

                    if should_autoplay {
                        trigger_play(
                            api,
                            playback,
                            inner_weak,
                            play_state,
                            on_error,
                            false,
                            play_whole_series.get(),
                        );
                    }
                }
                Ok(Err(e)) => {
                    inner_rc.borrow().spinner.stop();
                    eprintln!("detail load error: {e}");
                }
                Err(_) => {
                    inner_rc.borrow().spinner.stop();
                }
            }
        });
    }
}

fn spawn_detail_cache_load(
    api: &Api,
    item_id: &str,
    inner: &Rc<RefCell<DetailInner>>,
    play_state: &Rc<RefCell<PlayState>>,
    load: &super::media_page::PageLoad,
    network_done: &Rc<Cell<bool>>,
) {
    let Some(scope) = CacheScope::from_session(&api.snapshot()) else {
        return;
    };
    let cache_item_id = item_id.to_string();
    let (tx, rx) = bounded(1);
    runtime().spawn(async move {
        let cached: Option<BaseItemDto> =
            cache::read_json(&scope, "details", &[&cache_item_id]).await;
        let _ = tx.send(cached).await;
    });

    let api = api.clone();
    let inner_weak = Rc::downgrade(inner);
    let play_state = play_state.clone();
    let load = load.clone();
    let network_done = network_done.clone();
    glib::spawn_future_local(async move {
        let Ok(Some(item)) = rx.recv().await else {
            return;
        };
        if network_done.get() || !load.is_current(&api) {
            return;
        }
        let Some(inner_rc) = inner_weak.upgrade() else {
            return;
        };
        if play_state.borrow().item.as_ref() == Some(&item) {
            inner_rc.borrow().spinner.stop();
            return;
        }
        let mut detail = inner_rc.borrow_mut();
        detail.populate(&api, &item, &play_state);
        detail.spinner.stop();
        let tag = item.image_tag("Primary");
        let image_id = item.id.clone().unwrap_or_default();
        detail
            .poster
            .load_item_image(&api, &image_id, "Primary", tag, 480);
    });
}

fn load_episode_season_shelf(
    api: &Api,
    item: &BaseItemDto,
    inner_weak: &InnerWeak,
    open_item: Option<Navigate>,
    play_item: Option<Play>,
    load: &super::media_page::PageLoad,
) {
    let (Some(series_id), Some(season_id)) = (item.series_id.clone(), item.season_id.clone())
    else {
        return;
    };
    let season_name = item.season_name.clone();
    let current_id = item.id.clone().unwrap_or_default();
    let shelf_api = api.clone();
    let shelf_detail_api = api.clone();
    let shelf_inner = inner_weak.clone();
    let shelf_load = load.clone();
    let fetch_season_id = season_id.clone();
    let (shelf_tx, shelf_rx) = bounded(1);
    runtime().spawn(async move {
        let result = shelf_api.episodes(&series_id, Some(&fetch_season_id)).await;
        let _ = shelf_tx.send(result).await;
    });
    glib::spawn_future_local(async move {
        let Ok(Ok(episodes)) = shelf_rx.recv().await else {
            return;
        };
        if !shelf_load.is_current(&shelf_detail_api) {
            return;
        }
        if let Some(detail) = shelf_inner.upgrade() {
            detail.borrow_mut().populate_season(
                &shelf_detail_api,
                &season_id,
                &current_id,
                season_name.as_deref(),
                episodes,
                open_item,
                play_item,
            );
        }
    });
}

fn video_quality_badge(item: &BaseItemDto) -> Option<String> {
    let source = item.media_sources.as_ref()?.first()?;
    let video = source
        .media_streams
        .as_ref()?
        .iter()
        .find(|stream| stream.stream_type == "Video")?;
    let height = video.height.unwrap_or(0);
    let width = video.width.unwrap_or(0);
    let res = if width >= 3800 || height >= 2100 {
        Some("4K")
    } else if width >= 1900 || height >= 1000 {
        Some("1080p")
    } else if width >= 1200 || height >= 700 {
        Some("720p")
    } else if height > 0 {
        Some("SD")
    } else {
        None
    };
    let codec = video
        .codec
        .as_deref()
        .and_then(|c| match c.to_ascii_lowercase().as_str() {
            "hevc" | "h265" => Some("HEVC"),
            "av1" => Some("AV1"),
            "h264" => Some("H.264"),
            "vp9" => Some("VP9"),
            _ => None,
        });
    match (res, codec) {
        (Some(r), Some(c)) => Some(format!("{r} · {c}")),
        (Some(r), None) => Some(r.to_string()),
        (None, Some(c)) => Some(c.to_string()),
        (None, None) => None,
    }
}

fn build_detail_header() -> HeaderWidgets {
    let poster = AsyncImage::new();
    let poster_layout = DetailPoster::new(&poster.picture);

    let breadcrumb_icon = gtk::Image::from_icon_name("go-previous-symbolic");
    breadcrumb_icon.set_pixel_size(14);
    let breadcrumb_label = gtk::Label::new(None);
    breadcrumb_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let breadcrumb_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    breadcrumb_box.append(&breadcrumb_icon);
    breadcrumb_box.append(&breadcrumb_label);
    let series_breadcrumb = gtk::Button::new();
    series_breadcrumb.set_child(Some(&breadcrumb_box));
    series_breadcrumb.set_has_frame(false);
    series_breadcrumb.add_css_class("flat");
    series_breadcrumb.add_css_class("media-breadcrumb");
    series_breadcrumb.set_halign(gtk::Align::Start);
    series_breadcrumb.set_cursor_from_name(Some("pointer"));
    series_breadcrumb.set_tooltip_text(Some("Open series"));
    series_breadcrumb.set_visible(false);

    let kicker_label = gtk::Label::new(None);
    kicker_label.set_xalign(0.0);
    kicker_label.add_css_class("media-kicker");
    kicker_label.set_visible(false);

    let title_label = gtk::Label::new(None);
    title_label.set_xalign(0.0);
    title_label.set_hexpand(true);
    title_label.set_wrap(true);
    title_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    title_label.add_css_class("title-1");

    let meta_chips = adw::WrapBox::new();
    meta_chips.set_child_spacing(8);
    meta_chips.set_line_spacing(8);
    meta_chips.set_halign(gtk::Align::Start);
    meta_chips.set_visible(false);

    let play_button = primary_pill_button("Play");
    play_button.set_sensitive(false);

    let resume_button = primary_pill_button("Resume");
    resume_button.set_visible(false);

    let restart_button = gtk::Button::with_label("Start Over");
    restart_button.add_css_class("media-action-secondary");
    restart_button.set_halign(gtk::Align::Start);
    restart_button.set_valign(gtk::Align::Center);
    restart_button.set_visible(false);

    let watched_button = gtk::Button::new();
    watched_button.add_css_class("circular");
    watched_button.set_halign(gtk::Align::Start);
    watched_button.set_valign(gtk::Align::Center);
    watched_button.set_size_request(44, 44);
    watched_button.set_sensitive(false);

    let spinner = gtk::Spinner::new();
    spinner.set_halign(gtk::Align::Start);
    spinner.set_valign(gtk::Align::Center);

    let buttons = adw::WrapBox::new();
    buttons.set_child_spacing(10);
    buttons.set_line_spacing(10);
    buttons.set_margin_top(6);
    buttons.append(&play_button);
    buttons.append(&resume_button);
    buttons.append(&restart_button);
    buttons.append(&watched_button);
    buttons.append(&spinner);

    let info = gtk::Box::new(gtk::Orientation::Vertical, 10);
    info.set_vexpand(false);
    info.set_hexpand(true);
    info.set_valign(gtk::Align::Center);
    info.append(&series_breadcrumb);
    info.append(&kicker_label);
    info.append(&title_label);
    info.append(&meta_chips);
    info.append(&buttons);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 28);
    header.set_hexpand(true);
    header.append(&poster_layout.frame);
    header.append(&info);

    HeaderWidgets {
        header,
        poster,
        poster_layout,
        series_breadcrumb,
        breadcrumb_label,
        kicker_label,
        title_label,
        meta_chips,
        play_button,
        resume_button,
        restart_button,
        watched_button,
        spinner,
    }
}

fn track_dropdown(labels: &[String], selected: u32) -> gtk::DropDown {
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let model = gtk::StringList::new(&label_refs);
    let dropdown = gtk::DropDown::new(Some(model), gtk::Expression::NONE);
    dropdown.set_hexpand(true);
    dropdown.set_halign(gtk::Align::Fill);

    let button_factory = gtk::SignalListItemFactory::new();
    button_factory.connect_setup(|_, list_item| {
        let Some(list_item) = list_item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_max_width_chars(1);
        list_item.set_child(Some(&label));
    });
    button_factory.connect_bind(|_, list_item| {
        let Some(list_item) = list_item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(label) = list_item.child().and_downcast::<gtk::Label>() else {
            return;
        };
        let text = list_item
            .item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string().to_string())
            .unwrap_or_default();
        label.set_text(&text);
    });
    dropdown.set_factory(Some(&button_factory));

    let list_factory = gtk::SignalListItemFactory::new();
    list_factory.connect_setup(|_, list_item| {
        let Some(list_item) = list_item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_wrap(true);
        label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        label.set_max_width_chars(56);
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        list_item
            .bind_property("selected", &check, "opacity")
            .transform_to(|_, is_selected: bool| Some(if is_selected { 1.0_f64 } else { 0.0_f64 }))
            .sync_create()
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&label);
        row.append(&check);
        list_item.set_child(Some(&row));
    });
    list_factory.connect_bind(|_, list_item| {
        let Some(list_item) = list_item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = list_item.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let Some(label) = row.first_child().and_downcast::<gtk::Label>() else {
            return;
        };
        let text = list_item
            .item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string().to_string())
            .unwrap_or_default();
        label.set_text(&text);
    });
    dropdown.set_list_factory(Some(&list_factory));

    dropdown.set_selected(selected);
    let sync_tooltip = |dd: &gtk::DropDown| {
        let tip = dd
            .selected_item()
            .and_downcast::<gtk::StringObject>()
            .map(|s| s.string().to_string())
            .filter(|s| !s.is_empty());
        dd.set_tooltip_text(tip.as_deref());
    };
    sync_tooltip(&dropdown);
    dropdown.connect_selected_notify(sync_tooltip);
    dropdown
}

fn track_card(icon_name: &str, title: &str) -> (gtk::Box, gtk::Box) {
    let icon = gtk::Image::from_icon_name(icon_name);
    icon.set_pixel_size(15);
    icon.add_css_class("dim-label");
    let label = gtk::Label::new(Some(title));
    label.set_xalign(0.0);
    label.add_css_class("media-track-label");
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    heading.append(&icon);
    heading.append(&label);

    let slot = gtk::Box::new(gtk::Orientation::Vertical, 4);
    slot.set_hexpand(true);

    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.set_hexpand(true);
    card.set_visible(false);
    card.append(&heading);
    card.append(&slot);
    (card, slot)
}

fn build_detail_body() -> BodyWidgets {
    let overview_label = gtk::Label::new(None);
    overview_label.set_xalign(0.0);
    overview_label.set_wrap(true);
    overview_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    overview_label.set_halign(gtk::Align::Fill);
    overview_label.set_vexpand(false);
    overview_label.add_css_class("media-overview");

    let about_section = gtk::Box::new(gtk::Orientation::Vertical, 8);
    about_section.append(&section("Overview"));
    about_section.append(&overview_label);
    about_section.set_visible(false);

    let (audio_card, audio_box) = track_card("audio-speakers-symbolic", "AUDIO");
    let (subtitle_card, subtitle_box) = track_card("media-view-subtitles-symbolic", "SUBTITLES");

    let track_grid = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    track_grid.set_hexpand(true);
    track_grid.set_halign(gtk::Align::Fill);
    track_grid.set_homogeneous(true);
    track_grid.append(&audio_card);
    track_grid.append(&subtitle_card);

    let tracks_section = gtk::Box::new(gtk::Orientation::Vertical, 10);
    tracks_section.append(&section("Playback Tracks"));
    tracks_section.append(&track_grid);
    tracks_section.set_visible(false);

    let season_label = section("More from this season");
    season_label.set_visible(false);
    let season_strip = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    season_strip.set_margin_top(4);
    season_strip.set_margin_bottom(14);
    season_strip.set_margin_start(2);
    season_strip.set_margin_end(2);
    let season_scroller = gtk::ScrolledWindow::new();
    season_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    season_scroller.set_propagate_natural_height(true);
    season_scroller.set_child(Some(&season_strip));
    season_scroller.set_visible(false);

    let trickplay_label = section("Scenes");
    trickplay_label.set_visible(false);
    let trickplay_scroller = gtk::ScrolledWindow::new();
    trickplay_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    trickplay_scroller.set_propagate_natural_height(true);
    trickplay_scroller.set_halign(gtk::Align::Fill);
    trickplay_scroller.set_visible(false);
    let trickplay_strip = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    trickplay_strip.set_margin_bottom(10);
    trickplay_scroller.set_child(Some(&trickplay_strip));

    let body = gtk::Box::new(gtk::Orientation::Vertical, 22);
    body.append(&about_section);
    body.append(&tracks_section);
    body.append(&season_label);
    body.append(&season_scroller);
    body.append(&trickplay_label);
    body.append(&trickplay_scroller);

    BodyWidgets {
        body,
        about_section,
        overview_label,
        tracks_section,
        track_grid,
        audio_card,
        audio_box,
        subtitle_card,
        subtitle_box,
        season_label,
        season_strip,
        season_scroller,
        trickplay_label,
        trickplay_scroller,
        trickplay_strip,
    }
}

fn primary_pill_button(label: &str) -> gtk::Button {
    let button = gtk::Button::new();
    set_play_button_content(&button, label);
    button.add_css_class("suggested-action");
    button.add_css_class("pill");
    button.set_halign(gtk::Align::Start);
    button.set_size_request(-1, 44);
    button
}

fn wire_detail_actions(
    api: &Api,
    playback: &PlaybackManager,
    inner: &Rc<RefCell<DetailInner>>,
    play_state: &Rc<RefCell<PlayState>>,
    on_error: &ErrorSink,
    open_item: &Rc<RefCell<Option<Navigate>>>,
    play_whole_series: &Rc<Cell<bool>>,
) {
    let (breadcrumb_button, play_button, resume_button, restart_button, watched_button) = {
        let b = inner.borrow();
        (
            b.series_breadcrumb.clone(),
            b.play_button.clone(),
            b.resume_button.clone(),
            b.restart_button.clone(),
            b.watched_button.clone(),
        )
    };

    {
        let play_state = play_state.clone();
        let open_item = open_item.clone();
        breadcrumb_button.connect_clicked(move |_| {
            let target = {
                let state = play_state.borrow();
                state
                    .item
                    .as_ref()
                    .and_then(|item| Some((item.series_id.clone()?, item.series_name.clone()?)))
            };
            let navigate = open_item.borrow().clone();
            if let (Some((series_id, series_name)), Some(navigate)) = (target, navigate) {
                navigate(series_id, series_name, "Series".to_string());
            }
        });
    }

    for (button, resume) in [
        (play_button, false),
        (resume_button, true),
        (restart_button, false),
    ] {
        let api = api.clone();
        let playback = playback.clone();
        let inner_weak = Rc::downgrade(inner);
        let ps = play_state.clone();
        let err = on_error.clone();
        let play_whole_series = play_whole_series.clone();
        button.connect_clicked(move |_| {
            trigger_play(
                api.clone(),
                playback.clone(),
                inner_weak.clone(),
                ps.clone(),
                err.clone(),
                resume,
                play_whole_series.get(),
            );
        });
    }

    {
        let api = api.clone();
        let inner_weak = Rc::downgrade(inner);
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
            let generation = api.generation();
            button.set_sensitive(false);
            let api_request = api.clone();
            let (tx, rx) = bounded(1);
            runtime().spawn(async move {
                let result = if api_request.generation() != generation {
                    Err(anyhow::anyhow!("session changed"))
                } else {
                    api_request.mark_watched(&item_id, !watched).await
                };
                let _ = tx.send((item_id, result)).await;
            });
            let inner_weak = inner_weak.clone();
            let play_state = play_state.clone();
            let on_error = on_error.clone();
            let api = api.clone();
            glib::spawn_future_local(async move {
                let Ok((item_id, result)) = rx.recv().await else {
                    return;
                };
                if api.generation() != generation || play_state.borrow().item_id != item_id {
                    return;
                }
                let Some(inner_rc) = inner_weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(user_data) => {
                        inner_rc.borrow_mut().apply_user_data_to_current(
                            &api,
                            &user_data,
                            &play_state,
                        );
                    }
                    Err(error) => {
                        inner_rc.borrow().watched_button.set_sensitive(true);
                        notify_error(
                            &on_error,
                            format!("Could not sync watched state: {error:#}"),
                        );
                    }
                }
            });
        });
    }
}

fn notify_error(on_error: &ErrorSink, msg: String) {
    let sink = on_error.borrow().clone();
    if let Some(sink) = sink {
        sink(msg);
    }
}

fn trigger_play(
    api: Api,
    playback: PlaybackManager,
    inner_weak: InnerWeak,
    play_state: Rc<RefCell<PlayState>>,
    on_error: ErrorSink,
    resume: bool,
    play_whole_series: bool,
) {
    let Some(inner_rc) = inner_weak.upgrade() else {
        return;
    };
    {
        let b = inner_rc.borrow();
        if b.busy.get() {
            return;
        }
        b.busy.set(true);
        b.play_button.set_sensitive(false);
        b.resume_button.set_sensitive(false);
        b.restart_button.set_sensitive(false);
        b.spinner.start();
    }
    drop(inner_rc);

    let request = {
        let state = play_state.borrow();
        PlaybackRequest {
            item_id: state.item_id.clone(),
            item: state.item.clone(),
            tracks: TrackPreferences {
                aid: state.aid,
                sid: state.sid,
                subtitle_off: state.subtitle_off,
                external_subtitle_url: state.external_sub.clone(),
            },
            resume_ticks: if resume { state.resume_ticks } else { None },
            resume,
            play_whole_series,
        }
    };

    let generation = api.generation();
    let api_task = api.clone();
    let (tx, rx) = bounded(1);
    runtime().spawn(async move {
        let result = async {
            if api_task.generation() != generation {
                return Ok(());
            }
            let prepared = playback::prepare_item_playback(&api_task, request).await?;
            if api_task.generation() != generation {
                return Ok(());
            }
            playback.play_prepared(&api_task, prepared).await?;
            Ok(())
        }
        .await;
        let _ = tx.send(result).await;
    });

    glib::spawn_future_local(async move {
        let res = rx
            .recv()
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("playback task ended")));
        if let Some(inner_rc) = inner_weak.upgrade() {
            let b = inner_rc.borrow();
            b.busy.set(false);
            b.play_button.set_sensitive(true);
            b.resume_button.set_sensitive(true);
            b.restart_button.set_sensitive(true);
            b.spinner.stop();
        }
        if api.generation() == generation {
            if let Err(e) = &res {
                eprintln!("playback error: {e}");
                notify_error(&on_error, format!("{e:#}"));
            }
        }
    });
}

fn section(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.add_css_class("title-3");
    label.add_css_class("heading");
    label.add_css_class("media-section-title");
    label.set_margin_top(4);
    label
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
        let view = DetailView::new(api.clone(), PlaybackManager::new());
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
            if was_wide {
                poster.width() < wide_width
            } else {
                poster.width() <= wide_width
            },
            "poster did not respond to the narrow layout: actual={}x{}, requested={}x{}, viewport={}, narrow={}",
            poster.width(),
            poster.height(),
            poster.width_request(),
            poster.height_request(),
            view.widget.width(),
            poster.visible_child_name().as_deref() == Some("narrow")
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

    #[test]
    #[ignore = "requires a GTK display"]
    fn long_track_labels_do_not_stretch_detail_page_horizontally() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = DetailView::new(api.clone(), PlaybackManager::new());
        let movie = BaseItemDto {
            id: Some("movie-1".into()),
            name: Some("Властелин колец: братство кольца".into()),
            type_field: Some("Movie".into()),
            overview: Some(
                "Фродо Бэггинс отправляется в необыкновенное путешествие, чтобы уничтожить кольцо Саурона. Он пройдет путь от безмятежной деревни хоббитов до дымящихся пустошей Мордора."
                    .into(),
            ),
            primary_image_aspect_ratio: Some(2.0 / 3.0),
            media_sources: Some(vec![MediaSourceInfo {
                id: Some("src-1".into()),
                media_streams: Some(vec![
                    MediaStream {
                        stream_type: "Audio".into(),
                        index: Some(1),
                        display_title: Some(
                            "Dub, Мосфильм-Мастер + Позитив Мультимедиа - Russian - Dolby Digital - 5.1 - Default"
                                .into(),
                        ),
                        is_default: Some(true),
                        ..Default::default()
                    },
                    MediaStream {
                        stream_type: "Subtitle".into(),
                        index: Some(2),
                        display_title: Some(
                            "Russian Full Extended Commentary + Forced Signs & Songs (ASS)"
                                .into(),
                        ),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        view.inner
            .borrow_mut()
            .populate(&api, &movie, &view.play_state);

        let window = gtk::Window::builder()
            .default_width(1280)
            .default_height(900)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        window.allocate(1280, 900, -1, None);
        view.widget.allocate(1280, 900, -1, None);
        settle();

        let (overview_w, audio_w, sub_w, hadj_upper, hadj_page) = {
            let b = view.inner.borrow();
            let hadj = b.page.scroll.hadjustment();
            (
                b.overview_label.width(),
                b.audio_card.width(),
                b.subtitle_card.width(),
                hadj.upper(),
                hadj.page_size(),
            )
        };
        assert!(
            hadj_upper <= hadj_page + 1.0,
            "detail page overflowed horizontally: upper={hadj_upper}, page={hadj_page}, overview_w={overview_w}, audio_w={audio_w}, sub_w={sub_w}"
        );
        assert!(
            overview_w <= 1120,
            "overview stretched beyond clamp width: overview_w={overview_w}"
        );
        assert!(
            audio_w + sub_w <= 1120,
            "track dropdowns stretched beyond clamp width: audio_w={audio_w}, sub_w={sub_w}"
        );
        window.close();
    }
}
