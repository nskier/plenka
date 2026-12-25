use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;
use tokio::task::AbortHandle;

use super::media_page::{
    meta_chip, meta_chip_accent, meta_chip_badge, meta_chip_rating, meta_separator, ArtworkFrame,
    MediaPage, PageLayout,
};
use super::season::{CompactThumbnails, EpisodeRowMedia};
use crate::api::models::{items_content_eq, BaseItemDto, UserDataChangeItem};
use crate::api::Api;
use crate::ui::async_image::AsyncImage;
use crate::ui::detail::DetailSeed;
use crate::ui::media::{fully_watched, season_fully_watched, WatchedIndicator};
use crate::ui::series::{SeriesBundle, SeriesDelta, SeriesEvent};
use crate::ui::{card, runtime, set_play_button_content, Navigate, Play};

pub struct SeriesView {
    pub widget: gtk::Box,
    inner: Rc<SeriesInner>,
}

struct SeriesInner {
    api: Api,
    page: MediaPage,
    compact_thumbs: CompactThumbnails,
    poster: AsyncImage,
    title: gtk::Label,
    meta_chips: adw::WrapBox,
    overview: gtk::Label,
    overview_clamp: adw::Clamp,
    action: gtk::Button,
    watched: gtk::Button,
    watched_handler: RefCell<Option<glib::SignalHandlerId>>,
    seasons_section: gtk::Box,
    seasons: adw::WrapBox,
    episodes_summary: gtk::Label,
    episodes: gtk::ListBox,
    status: gtk::Label,
    navigate: RefCell<Option<Navigate>>,
    play: RefCell<Option<Play>>,
    action_target: RefCell<Option<BaseItemDto>>,
    autoplay: Cell<bool>,
    loaded_once: Cell<bool>,
    season_request: Cell<u64>,
    series_abort: RefCell<Option<AbortHandle>>,
    season_abort: RefCell<Option<AbortHandle>>,
    season_indicators: RefCell<HashMap<String, WatchedIndicator>>,
    episode_indicators: RefCell<HashMap<String, WatchedIndicator>>,
    seasons_state: RefCell<Vec<BaseItemDto>>,
    episode_state: RefCell<Vec<BaseItemDto>>,
    active_season_episodes: RefCell<Vec<String>>,
    selected_season: RefCell<Option<String>>,
    rendered_bundle: RefCell<Option<SeriesBundle>>,
    rendered_season_episodes: RefCell<Option<(String, Vec<BaseItemDto>)>>,
}

impl Drop for SeriesInner {
    fn drop(&mut self) {
        if let Some(handle) = self.series_abort.borrow_mut().take() {
            handle.abort();
        }
        if let Some(handle) = self.season_abort.borrow_mut().take() {
            handle.abort();
        }
    }
}

fn section_heading(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.add_css_class("title-3");
    label.add_css_class("heading");
    label.add_css_class("media-section-title");
    label
}

pub(super) fn set_watched_icon(button: &gtk::Button, watched: bool) {
    button.set_icon_name(if watched {
        "view-conceal-symbolic"
    } else {
        "view-reveal-symbolic"
    });
    if watched {
        button.add_css_class("media-watched-active");
    } else {
        button.remove_css_class("media-watched-active");
    }
    button.set_tooltip_text(Some(if watched {
        "Mark as unwatched"
    } else {
        "Mark as watched"
    }));
}

pub(super) fn configure_watched_button_with_change(
    button: &gtk::Button,
    api: &Api,
    item: &BaseItemDto,
    on_change: Option<Rc<dyn Fn(bool)>>,
) -> (Rc<Cell<bool>>, Option<glib::SignalHandlerId>) {
    let watched = fully_watched(item);
    let state = Rc::new(Cell::new(watched));
    let Some(id) = item.id.clone().filter(|id| !id.is_empty()) else {
        button.set_visible(false);
        return (state, None);
    };
    set_watched_icon(button, watched);
    button.set_visible(true);
    button.set_sensitive(true);
    let state_ref = state.clone();
    let api = api.clone();
    let handler = button.connect_clicked(move |button| {
        let next = !state.get();
        let generation = api.generation();
        state.set(next);
        set_watched_icon(button, next);
        if let Some(on_change) = &on_change {
            on_change(next);
        }
        button.set_sensitive(false);

        let (tx, rx) = bounded(1);
        let api_task = api.clone();
        let id = id.clone();
        runtime().spawn(async move {
            let result =
                crate::ui::series::mark_watched_with_cache(&api_task, generation, &id, next).await;
            let _ = tx.send(result).await;
        });

        let api_main = api.clone();
        let button = button.clone();
        let state = state.clone();
        let on_change = on_change.clone();
        glib::spawn_future_local(async move {
            let result = rx.recv().await;
            if api_main.generation() != generation {
                return;
            }
            if matches!(result, Ok(Err(_))) {
                state.set(!next);
                set_watched_icon(&button, !next);
                if let Some(on_change) = on_change {
                    on_change(!next);
                }
                button.set_tooltip_text(Some("Could not update watched state"));
            }
            button.set_sensitive(true);
        });
    });
    (state_ref, Some(handler))
}

impl SeriesView {
    pub fn new(api: Api) -> Self {
        crate::ui::style::ensure_registered();

        let poster = AsyncImage::new();
        let wide_poster = ArtworkFrame::new(&poster.picture);
        wide_poster.set_shape(200, 2.0 / 3.0);
        wide_poster.set_min_width(200);
        let narrow_picture = gtk::Picture::new();
        poster
            .picture
            .bind_property("paintable", &narrow_picture, "paintable")
            .sync_create()
            .build();
        let narrow_poster = ArtworkFrame::new(&narrow_picture);
        narrow_poster.set_shape(160, 2.0 / 3.0);
        let poster_stack = gtk::Stack::new();
        poster_stack.set_hhomogeneous(false);
        poster_stack.set_vhomogeneous(false);
        poster_stack.set_halign(gtk::Align::Start);
        poster_stack.set_valign(gtk::Align::Center);
        poster_stack.add_named(&wide_poster, Some("wide"));
        poster_stack.add_named(&narrow_poster, Some("narrow"));
        poster_stack.set_visible_child_name("wide");

        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.add_css_class("title-1");

        let meta_chips = adw::WrapBox::new();
        meta_chips.set_child_spacing(8);
        meta_chips.set_line_spacing(8);
        meta_chips.set_halign(gtk::Align::Start);
        meta_chips.set_visible(false);

        let overview = gtk::Label::new(None);
        overview.set_xalign(0.0);
        overview.set_wrap(true);
        overview.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        overview.add_css_class("media-overview");
        let overview_clamp = adw::Clamp::new();
        overview_clamp.set_maximum_size(680);
        overview_clamp.set_tightening_threshold(680);
        overview_clamp.set_halign(gtk::Align::Start);
        overview_clamp.set_child(Some(&overview));
        overview_clamp.set_visible(false);

        let action = gtk::Button::new();
        action.add_css_class("suggested-action");
        action.add_css_class("pill");
        action.set_halign(gtk::Align::Start);
        action.set_valign(gtk::Align::Center);
        action.set_size_request(-1, 44);
        action.set_visible(false);

        let watched = gtk::Button::new();
        watched.add_css_class("circular");
        watched.set_halign(gtk::Align::Start);
        watched.set_valign(gtk::Align::Center);
        watched.set_size_request(44, 44);
        watched.set_visible(false);

        let actions = adw::WrapBox::new();
        actions.set_child_spacing(10);
        actions.set_line_spacing(10);
        actions.set_halign(gtk::Align::Start);
        actions.set_margin_top(6);
        actions.append(&action);
        actions.append(&watched);

        let info = gtk::Box::new(gtk::Orientation::Vertical, 10);
        info.set_hexpand(true);
        info.set_valign(gtk::Align::Center);
        info.append(&title);
        info.append(&meta_chips);
        info.append(&overview_clamp);
        info.append(&actions);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 28);
        header.set_hexpand(true);
        header.append(&poster_stack);
        header.append(&info);

        let seasons = adw::WrapBox::new();
        seasons.set_child_spacing(8);
        seasons.set_line_spacing(8);
        seasons.set_halign(gtk::Align::Start);
        let seasons_section = gtk::Box::new(gtk::Orientation::Vertical, 10);
        seasons_section.append(&section_heading("Seasons"));
        seasons_section.append(&seasons);

        let episodes_title = section_heading("Episodes");
        episodes_title.set_hexpand(true);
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

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.add_css_class("dim-label");

        let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
        content.append(&seasons_section);
        content.append(&episodes_header);
        content.append(&status);
        content.append(&episodes);

        let page = MediaPage::new(&header, &content, PageLayout::Illustrated(poster_stack));
        let compact_thumbs = CompactThumbnails::new(&page);
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.append(&page.widget);

        let inner = Rc::new(SeriesInner {
            api,
            page,
            compact_thumbs,
            poster,
            title,
            meta_chips,
            overview,
            overview_clamp,
            action: action.clone(),
            watched,
            watched_handler: RefCell::new(None),
            seasons_section,
            seasons,
            episodes_summary,
            episodes,
            status,
            navigate: RefCell::new(None),
            play: RefCell::new(None),
            action_target: RefCell::new(None),
            autoplay: Cell::new(false),
            loaded_once: Cell::new(false),
            season_request: Cell::new(0),
            series_abort: RefCell::new(None),
            season_abort: RefCell::new(None),
            season_indicators: RefCell::new(HashMap::new()),
            episode_indicators: RefCell::new(HashMap::new()),
            seasons_state: RefCell::new(Vec::new()),
            episode_state: RefCell::new(Vec::new()),
            active_season_episodes: RefCell::new(Vec::new()),
            selected_season: RefCell::new(None),
            rendered_bundle: RefCell::new(None),
            rendered_season_episodes: RefCell::new(None),
        });

        let weak = Rc::downgrade(&inner);
        action.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let target = inner.action_target.borrow().clone();
            let play = inner.play.borrow().clone();
            if let (Some(episode), Some(play)) = (target, play) {
                play(episode);
            }
        });

        Self { widget, inner }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.inner.navigate.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.inner.play.borrow_mut() = Some(cb);
    }

    pub fn load(&self, series_id: &str, name: &str) {
        self.load_internal(series_id, name, false);
    }

    pub fn load_and_play(&self, series_id: &str, name: &str) {
        self.inner.autoplay.set(true);
        self.load_internal(series_id, name, false);
    }

    pub fn refresh(&self, series_id: &str, name: &str) {
        self.load_internal(series_id, name, true);
    }

    pub(crate) fn episode_seed(&self, episode_id: &str) -> Option<DetailSeed> {
        self.inner
            .rendered_bundle
            .borrow()
            .as_ref()
            .and_then(|bundle| bundle.episode_seed(episode_id))
    }

    pub fn apply_user_data_updates(&self, updates: &[UserDataChangeItem]) -> bool {
        let delta = {
            let mut bundle_ref = self.inner.rendered_bundle.borrow_mut();
            let Some(bundle) = bundle_ref.as_mut() else {
                return false;
            };
            let mut episode_state = self.inner.episode_state.borrow_mut();
            bundle.apply_user_data_updates(updates, &mut episode_state)
        };
        match delta {
            SeriesDelta::Unchanged => false,
            SeriesDelta::SeriesRootChanged => true,
            SeriesDelta::EpisodesUpdated => {
                self.inner.sync_watched_indicators();
                let summary_count = {
                    let active = self.inner.active_season_episodes.borrow();
                    let all_eps = self.inner.episode_state.borrow();
                    (!active.is_empty()).then(|| {
                        let watched = all_eps
                            .iter()
                            .filter(|ep| {
                                ep.id
                                    .as_deref()
                                    .is_some_and(|id| active.iter().any(|a| a == id))
                                    && fully_watched(ep)
                            })
                            .count();
                        (active.len(), watched)
                    })
                };
                if let Some((total, watched)) = summary_count {
                    self.inner
                        .episodes_summary
                        .set_text(&format!("{watched}/{total} watched"));
                }
                false
            }
        }
    }

    fn load_internal(&self, series_id: &str, name: &str, preserve_episode_content: bool) {
        let load = self.inner.page.begin(&self.inner.api, series_id);
        if let Some(handle) = self.inner.series_abort.borrow_mut().take() {
            handle.abort();
        }
        if !preserve_episode_content {
            if let Some(handle) = self.inner.season_abort.borrow_mut().take() {
                handle.abort();
            }
            self.inner.poster.clear();
            self.inner.season_indicators.borrow_mut().clear();
            self.inner.episode_indicators.borrow_mut().clear();
            self.inner.active_season_episodes.borrow_mut().clear();
            *self.inner.selected_season.borrow_mut() = None;
            *self.inner.rendered_bundle.borrow_mut() = None;
            *self.inner.rendered_season_episodes.borrow_mut() = None;
            self.inner.episodes_summary.set_text("");
            self.inner.status.set_text("Loading series…");
            for child in crate::ui::children(&self.inner.seasons) {
                self.inner.seasons.remove(&child);
            }
        }
        self.inner.title.set_text(name);
        if !self.inner.loaded_once.get() {
            self.inner.action.set_visible(false);
            self.inner.watched.set_visible(false);
        }

        let (rx, abort) = crate::ui::series::spawn_series_load(
            &self.inner.api,
            series_id,
            preserve_episode_content,
        );
        *self.inner.series_abort.borrow_mut() = Some(abort);

        let inner_weak = Rc::downgrade(&self.inner);
        let id = series_id.to_string();
        glib::spawn_future_local(async move {
            while let Ok(event) = rx.recv().await {
                let Some(inner) = inner_weak.upgrade() else {
                    return;
                };
                if !load.is_current(&inner.api) {
                    return;
                }
                match event {
                    SeriesEvent::Preview(series) => {
                        if inner.rendered_bundle.borrow().is_none() {
                            inner.apply_header_preview(&series);
                        }
                    }
                    SeriesEvent::Bundle(bundle) => {
                        inner.loaded_once.set(true);
                        if inner
                            .rendered_bundle
                            .borrow()
                            .as_ref()
                            .is_some_and(|cur| cur.content_eq(&bundle))
                        {
                            continue;
                        }
                        let (had_bundle, seasons_same) = {
                            let prev = inner.rendered_bundle.borrow();
                            match prev.as_ref() {
                                Some(cur) => {
                                    (true, items_content_eq(&cur.seasons, &bundle.seasons))
                                }
                                None => (false, false),
                            }
                        };
                        *inner.rendered_bundle.borrow_mut() = Some(bundle.clone());
                        let keep_seasons = (preserve_episode_content || had_bundle) && seasons_same;
                        let selected = inner.selected_season.borrow().clone();
                        let selected_eps = selected
                            .as_deref()
                            .and_then(|sid| bundle.episodes.get(sid).cloned());
                        inner.apply_loaded_series(&id, bundle, keep_seasons, &load, &inner_weak);
                        if keep_seasons {
                            if let (Some(sid), Some(eps)) = (selected, selected_eps) {
                                inner.render_episodes(&sid, eps, &inner_weak);
                            }
                        }
                    }
                    SeriesEvent::Done => {}
                    SeriesEvent::Error => {
                        inner.loaded_once.set(true);
                        inner.autoplay.set(false);
                        if inner.rendered_bundle.borrow().is_none() {
                            inner
                                .status
                                .set_text("Could not load this series. Reopen the page to retry.");
                        }
                    }
                }
            }
        });
    }
}

impl SeriesInner {
    fn apply_header_preview(&self, series: &BaseItemDto) {
        self.page.set_item(&self.api, series);
        if let Some(id) = series.id.as_deref().filter(|id| !id.is_empty()) {
            self.poster
                .load_item_image(&self.api, id, "Primary", series.image_tag("Primary"), 480);
        }
        self.title
            .set_text(series.name.as_deref().unwrap_or_default());
        let overview_text = series.overview.as_deref().unwrap_or("").trim();
        self.overview.set_text(overview_text);
        self.overview_clamp.set_visible(!overview_text.is_empty());
    }

    fn apply_loaded_series(
        &self,
        series_id: &str,
        cache: SeriesBundle,
        preserve_episode_content: bool,
        load: &super::media_page::PageLoad,
        self_weak: &Weak<SeriesInner>,
    ) {
        let SeriesBundle {
            series,
            seasons,
            next_up,
            episodes: cached_episodes,
        } = cache;

        self.page.set_item(&self.api, &series);
        if let (Some(id), Some(tag)) = (
            series.id.as_deref().filter(|id| !id.is_empty()),
            series.image_tag("Primary"),
        ) {
            self.poster
                .load_item_image(&self.api, id, "Primary", Some(tag), 480);
        } else {
            self.poster.clear();
        }
        self.title
            .set_text(series.name.as_deref().unwrap_or_default());

        let flat_episodes: Vec<BaseItemDto> = cached_episodes.values().flatten().cloned().collect();
        self.populate_meta_chips(&series, seasons.len(), &flat_episodes);

        let overview_text = series.overview.as_deref().unwrap_or("").trim();
        self.overview.set_text(overview_text);
        self.overview_clamp.set_visible(!overview_text.is_empty());

        *self.seasons_state.borrow_mut() = seasons.clone();
        *self.episode_state.borrow_mut() = flat_episodes;

        self.sync_watched_indicators();

        let next = next_up
            .iter()
            .find(|episode| episode.series_id.as_deref() == Some(series_id));
        let fallback = if next.is_none() {
            let episodes = self.episode_state.borrow().clone();
            pick_fallback_episode(episodes)
        } else {
            None
        };
        let selected = next.or(fallback.as_ref().map(|(episode, _)| episode));
        self.configure_series_actions(
            &series,
            selected,
            fallback.as_ref().is_some_and(|(_, r)| *r),
        );

        if preserve_episode_content {
            return;
        }
        self.season_indicators.borrow_mut().clear();
        for child in crate::ui::children(&self.seasons) {
            self.seasons.remove(&child);
        }
        let next_season_id =
            self.selected_season.borrow().clone().or_else(|| {
                next.and_then(|ep| ep.season_id.clone().or_else(|| ep.parent_id.clone()))
            });
        self.populate_season_buttons(
            series_id,
            seasons,
            next_season_id.as_deref(),
            load,
            self_weak,
        );
    }

    fn populate_meta_chips(
        &self,
        series: &BaseItemDto,
        season_count: usize,
        episodes: &[BaseItemDto],
    ) {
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

        if let Some(year) = series.production_year {
            push_item(&meta_chip(&year.to_string()), true);
        }
        if let Some(rating) = series.community_rating {
            push_item(&meta_chip_rating(rating), true);
        }
        if season_count > 0 {
            push_item(
                &meta_chip(&format!(
                    "{season_count} {}",
                    if season_count == 1 {
                        "Season"
                    } else {
                        "Seasons"
                    }
                )),
                true,
            );
        }
        if let Some(genres) = &series.genres {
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
        if let Some(official) = series.official_rating.as_deref().filter(|r| !r.is_empty()) {
            push_item(&meta_chip_badge(official), false);
        }
        if !episodes.is_empty() {
            let watched = episodes.iter().filter(|ep| fully_watched(ep)).count();
            let total = episodes.len();
            if watched == total {
                push_item(&meta_chip_accent("Watched"), true);
            } else if watched > 0 {
                push_item(
                    &meta_chip_accent(&format!("{watched} / {total} watched")),
                    true,
                );
            }
        }
        self.meta_chips.set_visible(count > 0);
    }

    fn sync_watched_indicators(&self) {
        let season_updates = {
            let seasons = self.seasons_state.borrow();
            let episodes = self.episode_state.borrow();
            seasons
                .iter()
                .filter_map(|season| {
                    let id = season.id.clone()?;
                    Some((id, season_fully_watched(season, &episodes)))
                })
                .collect::<Vec<_>>()
        };
        let episode_updates = {
            let episodes = self.episode_state.borrow();
            episodes
                .iter()
                .filter_map(|episode| {
                    let id = episode.id.clone()?;
                    Some((id, fully_watched(episode)))
                })
                .collect::<Vec<_>>()
        };
        let season_markers = self.season_indicators.borrow().clone();
        for (id, watched) in season_updates {
            if let Some(marker) = season_markers.get(&id) {
                marker.set_watched(watched);
            }
        }
        let episode_markers = self.episode_indicators.borrow().clone();
        for (id, watched) in episode_updates {
            if let Some(marker) = episode_markers.get(&id) {
                marker.set_watched(watched);
            }
        }
    }

    fn configure_series_actions(
        &self,
        series: &BaseItemDto,
        selected: Option<&BaseItemDto>,
        rewatch: bool,
    ) {
        let next_label =
            selected.map(|episode| format!("Next up: {}", card::episode_label(episode)));
        let action_for_watch = self.action.clone();
        let watch_change: Rc<dyn Fn(bool)> = Rc::new(move |is_watched| {
            if is_watched {
                set_play_button_content(&action_for_watch, "Rewatch");
            } else if let Some(label) = &next_label {
                set_play_button_content(&action_for_watch, label);
            }
        });
        if let Some(handler) = self.watched_handler.borrow_mut().take() {
            self.watched.disconnect(handler);
        }
        let (_, handler) = configure_watched_button_with_change(
            &self.watched,
            &self.api,
            series,
            Some(watch_change),
        );
        *self.watched_handler.borrow_mut() = handler;

        if let Some(episode) = selected {
            let has_progress = episode
                .user_data
                .as_ref()
                .and_then(|user_data| user_data.playback_position_ticks)
                .is_some_and(|ticks| {
                    ticks > 0
                        && !episode
                            .user_data
                            .as_ref()
                            .and_then(|user_data| user_data.played)
                            .unwrap_or(false)
                });
            if rewatch {
                set_play_button_content(&self.action, "Rewatch");
            } else if has_progress {
                set_play_button_content(
                    &self.action,
                    &format!("Resume: {}", card::episode_label(episode)),
                );
            } else {
                set_play_button_content(
                    &self.action,
                    &format!("Next up: {}", card::episode_label(episode)),
                );
            }
            self.action.set_visible(true);
            let mut target_episode = episode.clone();
            if target_episode
                .type_field
                .as_deref()
                .is_none_or(str::is_empty)
            {
                target_episode.type_field = Some("Episode".into());
            }
            *self.action_target.borrow_mut() = Some(target_episode.clone());
            if self.autoplay.replace(false) {
                let play = self.play.borrow().clone();
                if let Some(play) = play {
                    play(target_episode);
                }
            }
        } else {
            self.action.set_visible(false);
            *self.action_target.borrow_mut() = None;
            self.autoplay.set(false);
        }
    }

    fn populate_season_buttons(
        &self,
        series_id: &str,
        seasons: Vec<BaseItemDto>,
        next_season_id: Option<&str>,
        load: &super::media_page::PageLoad,
        self_weak: &Weak<SeriesInner>,
    ) {
        let mut first: Option<gtk::ToggleButton> = None;
        let mut selected: Option<gtk::ToggleButton> = None;
        let episode_snapshot = self.episode_state.borrow().clone();
        self.seasons_section.set_visible(!seasons.is_empty());

        for season in seasons {
            let Some(season_id) = season.id.clone().filter(|id| !id.is_empty()) else {
                continue;
            };
            let button = gtk::ToggleButton::with_label(season.name.as_deref().unwrap_or("Season"));
            button.add_css_class("season-pill");
            button.set_cursor_from_name(Some("pointer"));
            if let Some(label) = button
                .child()
                .and_then(|child| child.downcast::<gtk::Label>().ok())
            {
                label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                label.set_max_width_chars(24);
            }
            let frame = gtk::Overlay::new();
            frame.set_child(Some(&button));
            let marker = WatchedIndicator::add_to_season(
                &frame,
                season_fully_watched(&season, &episode_snapshot),
            );
            self.season_indicators
                .borrow_mut()
                .insert(season_id.clone(), marker);
            if let Some(first) = &first {
                button.set_group(Some(first));
            } else {
                first = Some(button.clone());
            }
            if next_season_id == Some(&season_id) {
                selected = Some(button.clone());
            }

            let weak = self_weak.clone();
            let id = series_id.to_string();
            let load = load.clone();
            button.connect_toggled(move |button| {
                if !button.is_active() {
                    return;
                }
                if let Some(inner) = weak.upgrade() {
                    inner.load_season_episodes(&id, &season_id, &load, &weak);
                }
            });
            self.seasons.append(&frame);
        }

        if let Some(button) = selected.or(first) {
            button.set_active(true);
        } else {
            self.status.set_text("No seasons available.");
        }
    }

    fn load_season_episodes(
        &self,
        series_id: &str,
        season_id: &str,
        load: &super::media_page::PageLoad,
        self_weak: &Weak<SeriesInner>,
    ) {
        if !load.is_current(&self.api) {
            return;
        }
        let serial = self.season_request.get().wrapping_add(1);
        self.season_request.set(serial);
        if let Some(handle) = self.season_abort.borrow_mut().take() {
            handle.abort();
        }
        let same_season = self
            .rendered_season_episodes
            .borrow()
            .as_ref()
            .is_some_and(|(sid, _)| sid == season_id);
        *self.selected_season.borrow_mut() = Some(season_id.to_string());
        if !same_season {
            *self.rendered_season_episodes.borrow_mut() = None;
            self.compact_thumbs.clear();
            self.episode_indicators.borrow_mut().clear();
            for child in crate::ui::children(&self.episodes) {
                self.episodes.remove(&child);
            }
            self.status.set_text("Loading episodes…");
            self.status.set_visible(true);
        }

        let (rx, abort) =
            crate::ui::series::spawn_season_episodes_load(&self.api, series_id, season_id);
        *self.season_abort.borrow_mut() = Some(abort);

        let weak = self_weak.clone();
        let load = load.clone();
        let season_id = season_id.to_string();
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else {
                return;
            };
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if !load.is_current(&inner.api) || inner.season_request.get() != serial {
                return;
            }
            match result {
                Ok(items) => inner.render_episodes(&season_id, items, &weak),
                Err(_) => inner
                    .status
                    .set_text("Could not load episodes. Select another season and try again."),
            }
        });
    }

    fn render_episodes(
        &self,
        season_id: &str,
        mut items: Vec<BaseItemDto>,
        self_weak: &Weak<SeriesInner>,
    ) {
        items.sort_by_key(|episode| episode.index_number.unwrap_or(0));
        if self
            .rendered_season_episodes
            .borrow()
            .as_ref()
            .is_some_and(|(sid, cur)| sid == season_id && items_content_eq(cur, &items))
        {
            return;
        }
        *self.rendered_season_episodes.borrow_mut() = Some((season_id.to_string(), items.clone()));
        self.compact_thumbs.clear();
        self.episode_indicators.borrow_mut().clear();
        for child in crate::ui::children(&self.episodes) {
            self.episodes.remove(&child);
        }
        self.status.set_text("No episodes available.");
        self.status.set_visible(items.is_empty());
        self.episodes.set_visible(!items.is_empty());
        let active_ids: Vec<String> = items.iter().filter_map(|ep| ep.id.clone()).collect();
        *self.active_season_episodes.borrow_mut() = active_ids;
        self.update_season_summary(&items);

        let image_width = super::season::episode_image_width(&items);
        let image_aspect_ratio = super::season::episode_image_aspect_ratio(&items);
        let navigate = self.navigate.borrow().clone();

        let on_watch_change: Rc<dyn Fn(String, bool)> = {
            let weak = self_weak.clone();
            Rc::new(move |id, watched| {
                if let Some(inner) = weak.upgrade() {
                    inner.handle_episode_watch_change(&id, watched);
                }
            })
        };

        for item in items {
            let indicator = WatchedIndicator::new(fully_watched(&item));
            if let Some(id) = &item.id {
                self.episode_indicators
                    .borrow_mut()
                    .insert(id.clone(), indicator.clone());
            }
            self.episodes.append(&super::season::episode_row(
                &self.api,
                &item,
                navigate.clone(),
                EpisodeRowMedia {
                    image_width,
                    image_aspect_ratio,
                    compact_thumbs: Some(&self.compact_thumbs),
                    on_watch_change: Some(on_watch_change.clone()),
                    indicator: Some(indicator),
                },
            ));
        }
    }

    fn update_season_summary(&self, items: &[BaseItemDto]) {
        if items.is_empty() {
            self.episodes_summary.set_text("");
            return;
        }
        let watched = items.iter().filter(|ep| fully_watched(ep)).count();
        let total = items.len();
        self.episodes_summary.set_text(&format!(
            "{total} {}  ·  {watched} watched",
            if total == 1 { "episode" } else { "episodes" }
        ));
    }

    fn handle_episode_watch_change(&self, episode_id: &str, watched: bool) {
        let (season_updates, all_watched, next_target, active_summary) = {
            let mut episodes = self.episode_state.borrow_mut();
            if let Some(episode) = episodes
                .iter_mut()
                .find(|episode| episode.id.as_deref() == Some(episode_id))
            {
                episode.user_data.get_or_insert_default().played = Some(watched);
            }
            episodes.sort_by_key(|episode| {
                (
                    episode.parent_index_number.unwrap_or(0),
                    episode.index_number.unwrap_or(0),
                )
            });

            let seasons = self.seasons_state.borrow();
            let season_updates = seasons
                .iter()
                .filter_map(|season| {
                    let id = season.id.clone()?;
                    Some((id, season_fully_watched(season, &episodes)))
                })
                .collect::<Vec<_>>();

            let all_watched = !episodes.is_empty() && episodes.iter().all(fully_watched);
            let selected = episodes
                .iter()
                .find(|episode| !fully_watched(episode))
                .or_else(|| episodes.first())
                .map(|episode| {
                    let mut target = episode.clone();
                    if target.type_field.as_deref().is_none_or(str::is_empty) {
                        target.type_field = Some("Episode".into());
                    }
                    let label = card::episode_label(episode);
                    (target, label)
                });
            let active_ids = self.active_season_episodes.borrow();
            let active_summary = if active_ids.is_empty() {
                None
            } else {
                let total = active_ids.len();
                let watched_count = episodes
                    .iter()
                    .filter(|ep| {
                        ep.id
                            .as_deref()
                            .is_some_and(|id| active_ids.iter().any(|a| a == id))
                            && fully_watched(ep)
                    })
                    .count();
                Some((total, watched_count))
            };
            (season_updates, all_watched, selected, active_summary)
        };

        if let Some((total, watched_count)) = active_summary {
            self.episodes_summary.set_text(&format!(
                "{total} {}  ·  {watched_count} watched",
                if total == 1 { "episode" } else { "episodes" }
            ));
        }

        let season_markers = self.season_indicators.borrow().clone();
        for (season_id, season_watched) in season_updates {
            if let Some(marker) = season_markers.get(&season_id) {
                marker.set_watched(season_watched);
            }
        }

        set_watched_icon(&self.watched, all_watched);
        if let Some((episode, ep_label)) = next_target {
            let label = if all_watched {
                "Rewatch".to_string()
            } else {
                format!("Next up: {ep_label}")
            };
            set_play_button_content(&self.action, &label);
            *self.action_target.borrow_mut() = Some(episode);
            self.action.set_visible(true);
        }
    }
}

fn pick_fallback_episode(mut episodes: Vec<BaseItemDto>) -> Option<(BaseItemDto, bool)> {
    episodes.sort_by_key(|episode| {
        (
            episode.parent_index_number.unwrap_or(0),
            episode.index_number.unwrap_or(0),
        )
    });
    let first_unwatched = episodes.iter().find(|episode| !fully_watched(episode));
    first_unwatched
        .cloned()
        .map(|episode| (episode, false))
        .or_else(|| episodes.into_iter().next().map(|episode| (episode, true)))
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    fn settle() {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn series_scroll_viewport_fills_window() {
        gtk::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://localhost", "test".into()));
        let view = SeriesView::new(api);
        set_play_button_content(&view.inner.action, "Play S1:E8");
        view.inner.action.set_visible(true);
        view.inner.watched.set_icon_name("view-reveal-symbolic");
        view.inner.watched.set_visible(true);
        view.inner
            .title
            .set_text("A series with a long title that should fit the header");
        view.inner
            .overview
            .set_text(&"A longer series description. ".repeat(30));
        view.inner.overview_clamp.set_visible(true);
        let window = gtk::Window::builder()
            .default_width(1300)
            .default_height(800)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        let _ = view
            .widget
            .first_child()
            .unwrap()
            .downcast::<adw::BreakpointBin>()
            .unwrap();
        let scroller = view.inner.page.scroll.clone();
        assert_eq!(scroller.height(), view.widget.height());
        assert!(view.inner.overview.width() <= 690);
        let wide = view.inner.overview.width();
        window.set_child(gtk::Widget::NONE);
        let narrow_container = adw::Clamp::new();
        narrow_container.set_maximum_size(420);
        narrow_container.set_tightening_threshold(420);
        narrow_container.set_child(Some(&view.widget));
        window.set_child(Some(&narrow_container));
        settle();
        // Drive the replacement root's layout even without a Broadway browser.
        narrow_container.allocate(window.width(), window.height(), -1, None);
        settle();
        let title_bounds = view.inner.title.compute_bounds(&view.widget).unwrap();
        let action_bounds = view.inner.action.compute_bounds(&view.widget).unwrap();
        assert!(
            action_bounds.y() >= title_bounds.y() + title_bounds.height(),
            "title {title_bounds:?}, action {action_bounds:?}, width {}",
            view.widget.width()
        );
        assert_eq!(
            view.inner.title.ellipsize(),
            gtk::pango::EllipsizeMode::None
        );
        let watched_bounds = view.inner.watched.compute_bounds(&view.widget).unwrap();
        assert_eq!(watched_bounds.width(), watched_bounds.height());
        assert_eq!(watched_bounds.height(), action_bounds.height());
        assert!(
            view.inner.overview.width() < wide,
            "content: {}, previous: {wide}, window: {}",
            view.inner.overview.width(),
            window.width()
        );
        assert_eq!(
            scroller.hadjustment().upper(),
            scroller.hadjustment().page_size()
        );
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn empty_series_keeps_compact_header_and_aligned_poster() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = SeriesView::new(api);
        view.inner.title.set_text("Тед Лассо");
        view.inner
            .overview
            .set_text("Тренер по американскому футболу неожиданно переезжает в Англию, чтобы возглавить профессиональный футбольный клуб.");
        view.inner.overview_clamp.set_visible(true);
        // No episodes: play action stays hidden while the circular watched toggle is visible.
        view.inner.action.set_visible(false);
        set_watched_icon(&view.inner.watched, true);
        view.inner.watched.set_visible(true);
        view.inner.status.set_text("No episodes available.");
        view.inner.status.set_visible(true);

        let window = gtk::Window::builder()
            .default_width(1280)
            .default_height(1500)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        window.allocate(1280, 1500, -1, None);
        view.widget.allocate(1280, 1500, -1, None);
        settle();

        let title_bounds = view.inner.title.compute_bounds(&view.widget).unwrap();
        let watched_bounds = view.inner.watched.compute_bounds(&view.widget).unwrap();
        let seasons_bounds = view
            .inner
            .seasons_section
            .compute_bounds(&view.widget)
            .unwrap();
        let header_height = seasons_bounds.y() - title_bounds.y();
        assert!(
            header_height < 420.0,
            "empty series header inflated vertically: header_height={header_height}, title={title_bounds:?}, watched={watched_bounds:?}, seasons={seasons_bounds:?}"
        );
        assert!(
            seasons_bounds.y() - (watched_bounds.y() + watched_bounds.height()) < 260.0,
            "excessive empty gap between hero actions and seasons: watched={watched_bounds:?}, seasons={seasons_bounds:?}"
        );
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn series_poster_keeps_full_width_beside_wrapping_overview_and_stacks_below_760() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = SeriesView::new(api);
        view.inner.title.set_text("Гангстерленд");
        view.inner.overview.set_text(
            "Харриганы и Стивенсоны, две враждующие лондонские криминальные семьи, вступают в схватку, которая грозит обрушением империй и разрушением жизней. Под перекрёстный огонь попадает Гарри Да Соуза.",
        );
        view.inner.overview_clamp.set_visible(true);
        set_play_button_content(&view.inner.action, "Resume: S1E05");
        view.inner.action.set_visible(true);
        view.inner.watched.set_icon_name("view-reveal-symbolic");
        view.inner.watched.set_visible(true);

        // At 800px (above the 760px breakpoint), the poster stays full 200px while the overview wraps.
        let window = gtk::Window::builder()
            .default_width(800)
            .default_height(900)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        window.allocate(800, 900, -1, None);
        view.widget.allocate(800, 900, -1, None);
        settle();

        let poster_wide = view
            .inner
            .poster
            .picture
            .parent()
            .unwrap()
            .compute_bounds(&view.widget)
            .unwrap();
        let title_wide = view.inner.title.compute_bounds(&view.widget).unwrap();
        let overview_wide = view.inner.overview.compute_bounds(&view.widget).unwrap();
        assert!(
            poster_wide.width() >= 199.0,
            "wide poster was squashed beside overview: poster={poster_wide:?}, overview={overview_wide:?}"
        );
        assert!(
            title_wide.x() >= poster_wide.x() + poster_wide.width(),
            "at 800px poster should sit beside the title: poster={poster_wide:?}, title={title_wide:?}"
        );
        assert!(
            overview_wide.width() < 560.0,
            "overview should wrap instead of squeezing the poster: overview={overview_wide:?}"
        );

        // At 700px (below the 760px breakpoint), the poster stacks cleanly on top.
        window.set_child(gtk::Widget::NONE);
        let narrow = adw::Clamp::new();
        narrow.set_maximum_size(700);
        narrow.set_tightening_threshold(700);
        narrow.set_child(Some(&view.widget));
        window.set_child(Some(&narrow));
        narrow.allocate(700, 900, -1, None);
        settle();
        narrow.allocate(700, 900, -1, None);
        settle();

        let poster_stack = view
            .inner
            .poster
            .picture
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .downcast::<gtk::Stack>()
            .unwrap();
        assert_eq!(
            poster_stack.visible_child_name().as_deref(),
            Some("narrow"),
            "at 700px series page should switch to top-stacked narrow poster"
        );
        let poster_stacked = poster_stack.compute_bounds(&view.widget).unwrap();
        let title_stacked = view.inner.title.compute_bounds(&view.widget).unwrap();
        assert!(
            poster_stacked.width() >= 159.0,
            "stacked poster should keep a comfortable width: poster={poster_stacked:?}"
        );
        assert!(
            title_stacked.y() >= poster_stacked.y() + poster_stacked.height(),
            "at 700px title should sit below the stacked poster: poster={poster_stacked:?}, title={title_stacked:?}"
        );
        window.close();
    }
}
