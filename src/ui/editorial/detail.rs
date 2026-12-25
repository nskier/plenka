use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;

use super::media_page::{
    make_spec_strip, populate_spec_strip, wrap_details_column, EditorialBand, EditorialSection,
    HeroTitle, MediaPage,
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

struct DetailInner {
    page: MediaPage,
    series_breadcrumb: gtk::Button,
    breadcrumb_label: gtk::Label,
    kicker_label: gtk::Label,
    hero_title: HeroTitle,
    subtitle_label: gtk::Label,
    spec_strip: adw::WrapBox,
    about_band: gtk::Box,
    overview_label: gtk::Label,
    tags_label: gtk::Label,
    play_button: gtk::Button,
    resume_button: gtk::Button,
    restart_button: gtk::Button,
    watched_button: gtk::Button,
    spinner: gtk::Spinner,
    tracks_band: gtk::Box,
    audio_row: gtk::Box,
    audio_slot: gtk::Box,
    subtitle_row: gtk::Box,
    subtitle_slot: gtk::Box,
    tracks_source: Option<MediaSourceInfo>,
    trickplay_band: gtk::Box,
    trickplay_scroller: gtk::ScrolledWindow,
    trickplay_strip: gtk::Box,
    trickplay_tiles: Rc<RefCell<Vec<TrickplayTile>>>,
    trickplay_key: Option<TrickplayKey>,
    season_band: gtk::Box,
    season_rail_label: gtk::Label,
    season_strip: gtk::Box,
    season_cards: HashMap<String, gtk::Box>,
    season_indicators: HashMap<String, WatchedIndicator>,
    loaded_season_id: Option<String>,
    busy: Cell<bool>,
}

impl DetailInner {
    fn populate(&mut self, api: &Api, item: &BaseItemDto, play_state: &Rc<RefCell<PlayState>>) {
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
            self.hero_title.clear_logo();
            self.hero_title.set_text(&episode_title);
        } else {
            self.series_breadcrumb.set_visible(false);
            self.kicker_label.set_visible(false);
            self.hero_title
                .set_text(&playback::item_display_title(item));
            self.hero_title.load_logo_for_item(api, item);
        }

        let subtitle = hero_subtitle(item);
        self.subtitle_label.set_text(&subtitle);
        self.subtitle_label.set_visible(!subtitle.is_empty());

        let overview = item.overview.as_deref().unwrap_or("").trim();
        self.overview_label.set_text(overview);
        let tags = editorial_tags(item);
        self.tags_label.set_text(&tags);
        self.tags_label.set_visible(!tags.is_empty());
        self.about_band
            .set_visible(!overview.is_empty() || !tags.is_empty());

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

        let watched = item
            .user_data
            .as_ref()
            .and_then(|user_data| user_data.played)
            .unwrap_or(false);
        let resume_ticks = item
            .user_data
            .as_ref()
            .and_then(|u| u.playback_position_ticks)
            .filter(|t| *t > 0)
            .filter(|_| !watched);

        self.populate_specs(item, watched, resume_ticks);

        self.play_button.set_sensitive(true);
        self.resume_button.set_sensitive(true);
        self.restart_button.set_sensitive(true);
        self.set_watched(watched);
        if let Some(id) = item.id.as_deref() {
            if let Some(indicator) = self.season_indicators.get(id) {
                indicator.set_watched(watched);
            }
            self.highlight_season_card(id);
        }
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
            self.populate_tracks(stub, play_state);
        } else {
            self.tracks_source = None;
            self.tracks_band.set_visible(false);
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

    fn populate_specs(&self, item: &BaseItemDto, watched: bool, resume_ticks: Option<i64>) {
        let mut specs: Vec<(String, String)> = Vec::new();
        if let Some(studio) = item
            .studios
            .as_ref()
            .and_then(|s| s.first())
            .and_then(|s| s.name.as_deref())
            .filter(|s| !s.is_empty())
        {
            specs.push(("STUDIO".into(), studio.to_string()));
        }
        if let Some(date) = &item.premiere_date {
            let display = if item.item_type() == "Episode" {
                date.get(..10).unwrap_or(date)
            } else {
                date.get(..4).unwrap_or(date)
            };
            if !display.is_empty() {
                specs.push(("RELEASED".into(), display.to_string()));
            }
        } else if let Some(year) = item.production_year {
            specs.push(("RELEASED".into(), year.to_string()));
        }
        if let Some(rating) = item.community_rating {
            specs.push(("RATING".into(), format!("★ {rating:.1}")));
        }
        if let Some(dur) = item.run_time_ticks.filter(|t| *t > 0) {
            let text = crate::ui::format_duration(Some(dur));
            if !text.is_empty() {
                specs.push(("RUNTIME".into(), text));
            }
        }
        if let Some(quality) = video_quality_badge(item) {
            specs.push(("VIDEO".into(), quality));
        }
        if let Some(container) = item.container.as_deref().filter(|c| !c.is_empty()) {
            specs.push(("FORMAT".into(), container.to_uppercase()));
        }
        let status = if watched {
            "Watched".to_string()
        } else if let Some(ticks) = resume_ticks {
            format!(
                "At {}",
                crate::ui::card::format_playback_seconds(ticks as f64 / 10_000_000.0)
            )
        } else {
            "Unwatched".to_string()
        };
        specs.push(("STATUS".into(), status));
        populate_spec_strip(&self.spec_strip, &specs);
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
        self.season_band.set_visible(false);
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
            .map(|name| name.to_uppercase())
            .unwrap_or_else(|| "THIS SEASON".to_string());
        self.season_rail_label.set_text(&heading);
        self.season_band.set_visible(true);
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
                280,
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
            self.watched_button
                .add_css_class("editorial-watched-active");
        } else {
            self.watched_button
                .remove_css_class("editorial-watched-active");
        }
        self.watched_button.set_tooltip_text(Some(if watched {
            "Mark as unwatched"
        } else {
            "Mark as watched"
        }));
        self.watched_button.set_sensitive(true);
    }

    fn populate_tracks(&mut self, source: &MediaSourceInfo, play_state: &Rc<RefCell<PlayState>>) {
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
        self.audio_row.set_visible(false);
        self.subtitle_row.set_visible(false);
        for child in crate::ui::children(&self.audio_slot) {
            self.audio_slot.remove(&child);
        }
        for child in crate::ui::children(&self.subtitle_slot) {
            self.subtitle_slot.remove(&child);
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
                self.audio_row.set_visible(true);
                let state = play_state.clone();
                let picker = track_picker(&labels, selected.unwrap_or(0), move |pos| {
                    if let Some(index) = indices.get(pos) {
                        state.borrow_mut().aid = Some(*index);
                    }
                });
                self.audio_slot.append(&picker);
            }
        }

        let mut has_subs = false;
        if !subs.is_empty() {
            has_subs = true;
            self.subtitle_row.set_visible(true);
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
            let state = play_state.clone();
            let picker = track_picker(&labels, 0, move |pos| {
                let Some((index, external)) = choices.get(pos) else {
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
            self.subtitle_slot.append(&picker);
        }
        self.tracks_band.set_visible(has_audio || has_subs);
    }

    fn clear_trickplay(&mut self) {
        self.trickplay_key = None;
        self.trickplay_band.set_visible(false);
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
        self.trickplay_band.set_visible(true);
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

struct HeroWidgets {
    hero: gtk::Box,
    series_breadcrumb: gtk::Button,
    breadcrumb_label: gtk::Label,
    kicker_label: gtk::Label,
    hero_title: HeroTitle,
    subtitle_label: gtk::Label,
    play_button: gtk::Button,
    resume_button: gtk::Button,
    restart_button: gtk::Button,
    watched_button: gtk::Button,
    spinner: gtk::Spinner,
}

impl DetailView {
    pub fn new(api: Api, playback: PlaybackManager) -> Self {
        style::ensure_registered();
        let hero_widgets = build_detail_hero();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let page = MediaPage::new(&hero_widgets.hero, &body);
        hero_widgets.hero_title.bind_responsive(&page);

        let details = gtk::Box::new(gtk::Orientation::Vertical, 0);
        details.set_hexpand(true);

        let spec_strip = make_spec_strip(&page);
        details.append(&spec_strip);

        // ABOUT editorial band
        let overview_label = gtk::Label::new(None);
        overview_label.set_xalign(0.0);
        overview_label.set_hexpand(true);
        overview_label.set_wrap(true);
        overview_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        overview_label.add_css_class("editorial-lead-copy");

        let tags_label = gtk::Label::new(None);
        tags_label.set_xalign(0.0);
        tags_label.set_wrap(true);
        tags_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        tags_label.add_css_class("editorial-tags");
        tags_label.set_visible(false);

        let overview_clamp = adw::Clamp::new();
        overview_clamp.set_maximum_size(860);
        overview_clamp.set_tightening_threshold(860);
        overview_clamp.set_halign(gtk::Align::Start);
        overview_clamp.set_child(Some(&overview_label));

        let about_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        about_content.set_hexpand(true);
        about_content.append(&overview_clamp);
        about_content.append(&tags_label);

        let about_band = EditorialBand::new(&page, "ABOUT", &about_content);
        about_band.widget.set_visible(false);
        details.append(&about_band.widget);

        // PLAYBACK TRACKS editorial band (borderless setting rows like reference screenshot 5)
        let (audio_row, audio_slot) = setting_row(&page, "Audio", "Language and channel mix");
        let (subtitle_row, subtitle_slot) =
            setting_row(&page, "Subtitles", "Captions and translations");

        let tracks_list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        tracks_list.set_hexpand(true);
        tracks_list.append(&audio_row);
        tracks_list.append(&subtitle_row);

        let tracks_band = EditorialBand::new(&page, "PLAY SETTINGS", &tracks_list);
        tracks_band.widget.set_visible(false);
        details.append(&tracks_band.widget);

        body.append(&wrap_details_column(&details));

        // MORE FROM SEASON full-width horizontal shelf
        let season_strip = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        season_strip.set_margin_top(2);
        season_strip.set_margin_bottom(12);
        let season_scroller = gtk::ScrolledWindow::new();
        season_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        season_scroller.set_propagate_natural_height(true);
        season_scroller.set_hexpand(true);
        season_scroller.set_child(Some(&season_strip));

        let season_band =
            EditorialSection::new("THIS SEASON", None::<&gtk::Widget>, &season_scroller);
        season_band.widget.set_visible(false);
        body.append(&season_band.widget);

        // SCENES (Trickplay stills) full-width horizontal shelf
        let trickplay_strip = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        trickplay_strip.set_margin_top(2);
        trickplay_strip.set_margin_bottom(12);
        let trickplay_scroller = gtk::ScrolledWindow::new();
        trickplay_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        trickplay_scroller.set_propagate_natural_height(true);
        trickplay_scroller.set_hexpand(true);
        trickplay_scroller.set_child(Some(&trickplay_strip));

        let trickplay_band =
            EditorialSection::new("SCENES", None::<&gtk::Widget>, &trickplay_scroller);
        trickplay_band.widget.set_visible(false);
        body.append(&trickplay_band.widget);

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.set_vexpand(true);
        outer.append(&page.widget);

        let trickplay_tiles = Rc::new(RefCell::new(Vec::new()));
        {
            let api = api.clone();
            let tiles = trickplay_tiles.clone();
            let hadj = trickplay_scroller.hadjustment();
            let api_changed = api.clone();
            let tiles_changed = tiles.clone();
            hadj.connect_value_changed(move |adj| {
                load_visible_trickplay_tiles(&api, adj, &tiles);
            });
            trickplay_scroller
                .hadjustment()
                .connect_changed(move |adj| {
                    load_visible_trickplay_tiles(&api_changed, adj, &tiles_changed);
                });
        }

        let inner = Rc::new(RefCell::new(DetailInner {
            page: page.clone(),
            series_breadcrumb: hero_widgets.series_breadcrumb,
            breadcrumb_label: hero_widgets.breadcrumb_label,
            kicker_label: hero_widgets.kicker_label,
            hero_title: hero_widgets.hero_title,
            subtitle_label: hero_widgets.subtitle_label,
            spec_strip,
            about_band: about_band.widget,
            overview_label,
            tags_label,
            play_button: hero_widgets.play_button,
            resume_button: hero_widgets.resume_button,
            restart_button: hero_widgets.restart_button,
            watched_button: hero_widgets.watched_button,
            spinner: hero_widgets.spinner,
            tracks_band: tracks_band.widget,
            audio_row,
            audio_slot,
            subtitle_row,
            subtitle_slot,
            tracks_source: None,
            trickplay_band: trickplay_band.widget,
            trickplay_scroller,
            trickplay_strip,
            trickplay_tiles,
            trickplay_key: None,
            season_band: season_band.widget,
            season_rail_label: season_band.heading_label,
            season_strip,
            season_cards: HashMap::new(),
            season_indicators: HashMap::new(),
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

    pub fn page(&self) -> &MediaPage {
        &self.page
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
        let same_item = self.play_state.borrow().item_id == item_id;
        self.play_state.borrow_mut().item_id = item_id.to_string();

        let open_item = self.open_item.borrow().clone();
        let play_item = self.play_item.borrow().clone();

        {
            let mut b = self.inner.borrow_mut();
            if !same_item {
                b.hero_title.clear_logo();
                b.hero_title.set_text(name);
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

fn hero_subtitle(item: &BaseItemDto) -> String {
    let mut parts = Vec::new();
    if let Some(studio) = item
        .studios
        .as_ref()
        .and_then(|s| s.first())
        .and_then(|s| s.name.as_deref())
        .filter(|s| !s.is_empty())
    {
        parts.push(studio.to_string());
    }
    if let Some(year) = item.production_year {
        parts.push(year.to_string());
    }
    if let Some(genres) = &item.genres {
        let joined: Vec<&str> = genres
            .iter()
            .map(String::as_str)
            .filter(|g| !g.is_empty())
            .take(2)
            .collect();
        if !joined.is_empty() {
            parts.push(joined.join(", "));
        }
    }
    if let Some(official) = item.official_rating.as_deref().filter(|r| !r.is_empty()) {
        parts.push(official.to_string());
    }
    parts.join("  ·  ")
}

fn editorial_tags(item: &BaseItemDto) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(genres) = &item.genres {
        for g in genres.iter().filter(|g| !g.is_empty()).take(4) {
            parts.push(g.to_uppercase());
        }
    }
    if let Some(official) = item.official_rating.as_deref().filter(|r| !r.is_empty()) {
        parts.push(official.to_uppercase());
    }
    if let Some(quality) = video_quality_badge(item) {
        parts.push(quality.to_uppercase());
    }
    parts.join("   /   ")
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

fn build_detail_hero() -> HeroWidgets {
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
    series_breadcrumb.add_css_class("editorial-breadcrumb");
    series_breadcrumb.set_halign(gtk::Align::Start);
    series_breadcrumb.set_cursor_from_name(Some("pointer"));
    series_breadcrumb.set_tooltip_text(Some("Open series"));
    series_breadcrumb.set_visible(false);

    let kicker_label = gtk::Label::new(None);
    kicker_label.set_xalign(0.0);
    kicker_label.add_css_class("editorial-kicker");
    kicker_label.set_visible(false);

    let hero_title = HeroTitle::new();

    let subtitle_label = gtk::Label::new(None);
    subtitle_label.set_xalign(0.0);
    subtitle_label.set_wrap(true);
    subtitle_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    subtitle_label.add_css_class("editorial-subtitle");
    subtitle_label.set_visible(false);

    let play_button = primary_pill_button("Play");
    play_button.set_sensitive(false);

    let resume_button = primary_pill_button("Resume");
    resume_button.set_visible(false);

    let restart_button = gtk::Button::from_icon_name("media-skip-backward-symbolic");
    restart_button.add_css_class("editorial-glass-icon");
    restart_button.set_halign(gtk::Align::Start);
    restart_button.set_valign(gtk::Align::Center);
    restart_button.set_tooltip_text(Some("Start over"));
    restart_button.set_cursor_from_name(Some("pointer"));
    restart_button.set_visible(false);

    let watched_button = gtk::Button::new();
    watched_button.add_css_class("editorial-glass-icon");
    watched_button.set_halign(gtk::Align::Start);
    watched_button.set_valign(gtk::Align::Center);
    watched_button.set_cursor_from_name(Some("pointer"));
    watched_button.set_sensitive(false);

    let spinner = gtk::Spinner::new();
    spinner.set_halign(gtk::Align::Start);
    spinner.set_valign(gtk::Align::Center);

    let buttons = adw::WrapBox::new();
    buttons.set_child_spacing(10);
    buttons.set_line_spacing(10);
    buttons.set_halign(gtk::Align::Start);
    buttons.set_margin_top(10);
    buttons.append(&play_button);
    buttons.append(&resume_button);
    buttons.append(&restart_button);
    buttons.append(&watched_button);
    buttons.append(&spinner);

    let hero = gtk::Box::new(gtk::Orientation::Vertical, 10);
    hero.set_hexpand(true);
    hero.set_halign(gtk::Align::Fill);
    hero.append(&series_breadcrumb);
    hero.append(&kicker_label);
    hero.append(&hero_title.widget);
    hero.append(&subtitle_label);
    hero.append(&buttons);

    HeroWidgets {
        hero,
        series_breadcrumb,
        breadcrumb_label,
        kicker_label,
        hero_title,
        subtitle_label,
        play_button,
        resume_button,
        restart_button,
        watched_button,
        spinner,
    }
}

fn setting_row(page: &MediaPage, title: &str, subtitle: &str) -> (gtk::Box, gtk::Box) {
    let title_label = gtk::Label::new(Some(title));
    title_label.set_xalign(0.0);
    title_label.add_css_class("editorial-setting-title");

    let subtitle_label = gtk::Label::new(Some(subtitle));
    subtitle_label.set_xalign(0.0);
    subtitle_label.add_css_class("editorial-setting-subtitle");

    let copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    copy.set_hexpand(true);
    copy.set_valign(gtk::Align::Center);
    copy.append(&title_label);
    copy.append(&subtitle_label);

    let slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    slot.set_valign(gtk::Align::Center);
    slot.set_size_request(320, -1);

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 20);
    row.add_css_class("editorial-setting-row");
    row.set_hexpand(true);
    row.set_visible(false);
    row.append(&copy);
    row.append(&slot);

    let row_weak = row.downgrade();
    let slot_weak = slot.downgrade();
    page.connect_compact(move |compact| {
        if let (Some(row), Some(slot)) = (row_weak.upgrade(), slot_weak.upgrade()) {
            row.set_orientation(if compact {
                gtk::Orientation::Vertical
            } else {
                gtk::Orientation::Horizontal
            });
            row.set_spacing(if compact { 8 } else { 20 });
            slot.set_size_request(if compact { -1 } else { 320 }, -1);
            slot.set_hexpand(compact);
        }
    });

    (row, slot)
}

fn track_picker<F>(labels: &[String], initial: usize, on_select: F) -> gtk::MenuButton
where
    F: Fn(usize) + 'static,
{
    let initial = initial.min(labels.len().saturating_sub(1));
    let initial_text = labels.get(initial).map(String::as_str).unwrap_or("");

    let value_label = gtk::Label::new(Some(initial_text));
    value_label.set_xalign(0.0);
    value_label.set_hexpand(true);
    value_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    value_label.set_max_width_chars(1);
    value_label.add_css_class("editorial-dropdown-label");

    let arrow = gtk::Image::from_icon_name("pan-down-symbolic");
    arrow.set_pixel_size(14);

    let button_content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    button_content.append(&value_label);
    button_content.append(&arrow);

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    list_box.set_margin_top(4);
    list_box.set_margin_bottom(4);
    list_box.set_margin_start(4);
    list_box.set_margin_end(4);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_propagate_natural_height(true);
    scroller.set_propagate_natural_width(true);
    scroller.set_max_content_height(320);
    scroller.set_child(Some(&list_box));

    let popover = gtk::Popover::new();
    popover.set_child(Some(&scroller));

    let button = gtk::MenuButton::new();
    button.add_css_class("editorial-dropdown");
    button.set_hexpand(true);
    button.set_halign(gtk::Align::Fill);
    button.set_child(Some(&button_content));
    button.set_popover(Some(&popover));
    button.set_tooltip_text((!initial_text.is_empty()).then_some(initial_text));
    button.set_cursor_from_name(Some("pointer"));

    let on_select = Rc::new(on_select);
    let checks: Rc<RefCell<Vec<gtk::Image>>> =
        Rc::new(RefCell::new(Vec::with_capacity(labels.len())));
    for (idx, text) in labels.iter().enumerate() {
        let item_label = gtk::Label::new(Some(text));
        item_label.set_xalign(0.0);
        item_label.set_hexpand(true);
        item_label.set_wrap(true);
        item_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        item_label.set_max_width_chars(52);

        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.set_opacity(if idx == initial { 1.0 } else { 0.0 });
        checks.borrow_mut().push(check.clone());

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.append(&item_label);
        row.append(&check);

        let choice = gtk::Button::new();
        choice.set_has_frame(false);
        choice.add_css_class("flat");
        choice.set_child(Some(&row));

        let on_select = on_select.clone();
        let checks = checks.clone();
        let value_label = value_label.clone();
        let button_weak = button.downgrade();
        let popover_weak = popover.downgrade();
        let text_owned = text.clone();
        choice.connect_clicked(move |_| {
            value_label.set_text(&text_owned);
            if let Some(btn) = button_weak.upgrade() {
                btn.set_tooltip_text((!text_owned.is_empty()).then_some(text_owned.as_str()));
            }
            for (i, img) in checks.borrow().iter().enumerate() {
                img.set_opacity(if i == idx { 1.0 } else { 0.0 });
            }
            on_select(idx);
            if let Some(pop) = popover_weak.upgrade() {
                pop.popdown();
            }
        });
        list_box.append(&choice);
    }

    button
}

fn primary_pill_button(label: &str) -> gtk::Button {
    let button = gtk::Button::new();
    set_play_button_content(&button, label);
    button.add_css_class("editorial-play-pill");
    button.set_halign(gtk::Align::Start);
    button.set_valign(gtk::Align::Center);
    button.set_cursor_from_name(Some("pointer"));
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

#[cfg(test)]
mod artwork_layout_tests {
    use super::*;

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
    fn editorial_detail_adapts_palette_and_keeps_long_tracks_clamped() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = DetailView::new(api.clone(), PlaybackManager::new());
        let movie = BaseItemDto {
            id: Some("movie-1".into()),
            name: Some("The Witcher: Wild Hunt".into()),
            type_field: Some("Movie".into()),
            production_year: Some(2015),
            community_rating: Some(9.3),
            run_time_ticks: Some(136_800_000_000),
            container: Some("mkv".into()),
            genres: Some(vec!["Fantasy".into(), "Adventure".into()]),
            overview: Some(
                "Geralt of Rivia journeys across a war-torn continent on an epic quest to find his adopted daughter Ciri."
                    .into(),
            ),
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
                            "Russian Full Extended Commentary + Forced Signs & Songs (ASS)".into(),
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

        // Apply a high-key snowy backdrop to verify light-canvas polarity auto-switches.
        let snow = glib::Bytes::from_owned([222u8, 228, 232, 255].repeat(320 * 180));
        let texture = gtk::gdk::MemoryTexture::new(
            320,
            180,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &snow,
            320 * 4,
        );
        view.page.set_test_backdrop(&texture.upcast());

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

        assert!(
            view.page.widget.has_css_class("canvas-light"),
            "bright misty backdrop should activate light editorial polarity"
        );
        let (overview_w, hadj_upper, hadj_page) = {
            let b = view.inner.borrow();
            let hadj = b.page.scroll.hadjustment();
            (b.overview_label.width(), hadj.upper(), hadj.page_size())
        };
        assert!(
            hadj_upper <= hadj_page + 1.0,
            "detail page overflowed horizontally: upper={hadj_upper}, page={hadj_page}"
        );
        assert!(
            overview_w <= 880,
            "overview stretched beyond prose clamp width: overview_w={overview_w}"
        );
        window.close();
    }
}
