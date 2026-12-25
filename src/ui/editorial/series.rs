use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;
use tokio::task::AbortHandle;

use super::media_page::{
    make_spec_strip, populate_spec_strip, wrap_details_column, EditorialBand, EditorialSection,
    HeroTitle, MediaPage,
};
use crate::api::models::BaseItemDto;
use crate::api::{Api, Session};
use crate::ui::cache::{self, CacheScope};
use crate::ui::media::{fully_watched, WatchedIndicator};
use crate::ui::virtual_list::{EpisodeListStyle, EpisodeListView, SeriesEpisodeIndex};
use crate::ui::{card, runtime, set_play_button_content, Navigate, Play};

pub struct SeriesView {
    pub widget: gtk::Box,
    inner: Rc<SeriesInner>,
}

struct SeriesInner {
    api: Api,
    page: MediaPage,
    hero_title: HeroTitle,
    subtitle: gtk::Label,
    spec_strip: adw::WrapBox,
    about_band: gtk::Box,
    overview: gtk::Label,
    tags: gtk::Label,
    action: gtk::Button,
    watched: gtk::Button,
    watched_handler: RefCell<Option<glib::SignalHandlerId>>,
    seasons_band: gtk::Box,
    seasons: adw::WrapBox,
    episodes_summary: gtk::Label,
    episodes: EpisodeListView,
    status: gtk::Label,
    play: RefCell<Option<Play>>,
    action_target: RefCell<Option<(String, String)>>,
    autoplay: Cell<bool>,
    loaded_once: Cell<bool>,
    series_abort: RefCell<Option<AbortHandle>>,
    season_indicators: RefCell<HashMap<String, WatchedIndicator>>,
    episode_index: RefCell<SeriesEpisodeIndex>,
    active_season_id: RefCell<Option<String>>,
}

impl Drop for SeriesInner {
    fn drop(&mut self) {
        if let Some(handle) = self.series_abort.borrow_mut().take() {
            handle.abort();
        }
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
struct SeriesCache {
    series: BaseItemDto,
    seasons: Vec<BaseItemDto>,
    next_up: Vec<BaseItemDto>,
    episodes: HashMap<String, Vec<BaseItemDto>>,
}

pub(super) fn set_watched_icon(button: &gtk::Button, watched: bool) {
    button.set_icon_name(if watched {
        "view-conceal-symbolic"
    } else {
        "view-reveal-symbolic"
    });
    if watched {
        button.add_css_class("editorial-watched-active");
    } else {
        button.remove_css_class("editorial-watched-active");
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
        api.emit_local_content_changed();
        button.set_sensitive(false);

        let (tx, rx) = bounded(1);
        let api_task = api.clone();
        let id = id.clone();
        runtime().spawn(async move {
            let result = if api_task.generation() != generation {
                Err(anyhow::anyhow!("session changed"))
            } else {
                api_task.mark_watched(&id, next).await
            };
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

        let hero_title = HeroTitle::new();

        let subtitle = gtk::Label::new(None);
        subtitle.set_xalign(0.0);
        subtitle.set_wrap(true);
        subtitle.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        subtitle.add_css_class("editorial-subtitle");
        subtitle.set_visible(false);

        let action = gtk::Button::new();
        action.add_css_class("editorial-play-pill");
        action.set_halign(gtk::Align::Start);
        action.set_valign(gtk::Align::Center);
        action.set_cursor_from_name(Some("pointer"));
        action.set_visible(false);

        let watched = gtk::Button::new();
        watched.add_css_class("editorial-glass-icon");
        watched.set_halign(gtk::Align::Start);
        watched.set_valign(gtk::Align::Center);
        watched.set_cursor_from_name(Some("pointer"));
        watched.set_visible(false);

        let actions = adw::WrapBox::new();
        actions.set_child_spacing(10);
        actions.set_line_spacing(10);
        actions.set_halign(gtk::Align::Start);
        actions.set_margin_top(10);
        actions.append(&action);
        actions.append(&watched);

        let hero = gtk::Box::new(gtk::Orientation::Vertical, 10);
        hero.set_hexpand(true);
        hero.append(&hero_title.widget);
        hero.append(&subtitle);
        hero.append(&actions);

        let episodes = EpisodeListView::new(api.clone(), EpisodeListStyle::Editorial);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let page = MediaPage::new_with_virtual_list(&hero, &body, &episodes.grid);
        hero_title.bind_responsive(&page);
        page.connect_compact({
            let episodes = episodes.clone();
            move |is_compact| episodes.set_compact(is_compact)
        });
        page.connect_large_screen({
            let episodes = episodes.clone();
            move |large| episodes.set_two_columns(large)
        });

        let details = gtk::Box::new(gtk::Orientation::Vertical, 0);
        details.set_hexpand(true);

        let spec_strip = make_spec_strip(&page);
        details.append(&spec_strip);

        // ABOUT editorial band
        let overview = gtk::Label::new(None);
        overview.set_xalign(0.0);
        overview.set_hexpand(true);
        overview.set_wrap(true);
        overview.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        overview.add_css_class("editorial-lead-copy");

        let tags = gtk::Label::new(None);
        tags.set_xalign(0.0);
        tags.set_wrap(true);
        tags.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        tags.add_css_class("editorial-tags");
        tags.set_visible(false);

        let overview_clamp = adw::Clamp::new();
        overview_clamp.set_maximum_size(860);
        overview_clamp.set_tightening_threshold(860);
        overview_clamp.set_halign(gtk::Align::Start);
        overview_clamp.set_child(Some(&overview));

        let about_col = gtk::Box::new(gtk::Orientation::Vertical, 0);
        about_col.set_hexpand(true);
        about_col.append(&overview_clamp);
        about_col.append(&tags);

        let about_band = EditorialBand::new(&page, "ABOUT", &about_col);
        about_band.widget.set_visible(false);
        details.append(&about_band.widget);

        body.append(&wrap_details_column(&details));

        // SEASONS full-width section
        let seasons = adw::WrapBox::new();
        seasons.set_child_spacing(8);
        seasons.set_line_spacing(8);
        seasons.set_halign(gtk::Align::Start);
        seasons.set_hexpand(true);
        let seasons_band = EditorialSection::new("SEASONS", None::<&gtk::Widget>, &seasons);
        seasons_band.widget.set_visible(false);
        body.append(&seasons_band.widget);

        // EPISODES full-width section header (virtualized grid follows directly below)
        let episodes_summary = gtk::Label::new(None);
        episodes_summary.set_xalign(1.0);
        episodes_summary.add_css_class("editorial-dim-text");
        episodes_summary.add_css_class("numeric");
        episodes_summary.set_visible(false);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.add_css_class("editorial-dim-text");

        let episodes_heading = gtk::Label::new(Some("EPISODES"));
        episodes_heading.set_xalign(0.0);
        episodes_heading.set_hexpand(true);
        episodes_heading.add_css_class("editorial-rail-label");

        let episodes_header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        episodes_header.append(&episodes_heading);
        episodes_header.append(&episodes_summary);

        let episodes_section_header = gtk::Box::new(gtk::Orientation::Vertical, 10);
        episodes_section_header.add_css_class("editorial-band");
        episodes_section_header.set_hexpand(true);
        episodes_section_header.append(&episodes_header);
        episodes_section_header.append(&status);
        body.append(&episodes_section_header);

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.append(&page.widget);

        let inner = Rc::new(SeriesInner {
            api,
            page,
            hero_title,
            subtitle,
            spec_strip,
            about_band: about_band.widget,
            overview,
            tags,
            action: action.clone(),
            watched,
            watched_handler: RefCell::new(None),
            seasons_band: seasons_band.widget,
            seasons,
            episodes_summary,
            episodes: episodes.clone(),
            status,
            play: RefCell::new(None),
            action_target: RefCell::new(None),
            autoplay: Cell::new(false),
            loaded_once: Cell::new(false),
            series_abort: RefCell::new(None),
            season_indicators: RefCell::new(HashMap::new()),
            episode_index: RefCell::new(SeriesEpisodeIndex::default()),
            active_season_id: RefCell::new(None),
        });

        {
            let weak = Rc::downgrade(&inner);
            episodes.set_on_watch_change(Some(Rc::new(move |id, is_watched| {
                if let Some(inner) = weak.upgrade() {
                    inner.handle_episode_watch_change(&id, is_watched);
                }
            })));
        }

        let weak = Rc::downgrade(&inner);
        action.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let target = inner.action_target.borrow().clone();
            let play = inner.play.borrow().clone();
            if let (Some((id, name)), Some(play)) = (target, play) {
                play(id, name, "Episode".into());
            }
        });

        Self { widget, inner }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        self.inner.episodes.set_open_item(Some(cb));
    }

    pub fn page(&self) -> &MediaPage {
        &self.inner.page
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

    fn load_internal(&self, series_id: &str, name: &str, preserve_episode_content: bool) {
        let load = self.inner.page.begin(&self.inner.api, series_id);
        if let Some(handle) = self.inner.series_abort.borrow_mut().take() {
            handle.abort();
        }
        if !preserve_episode_content {
            self.inner.hero_title.clear_logo();
            self.inner.season_indicators.borrow_mut().clear();
            self.inner.episode_index.borrow_mut().clear();
            *self.inner.active_season_id.borrow_mut() = None;
            self.inner.episodes.clear();
            self.inner.episodes_summary.set_text("");
            self.inner.episodes_summary.set_visible(false);
            self.inner.status.set_text("Loading series…");
            self.inner.status.set_visible(true);
            for child in crate::ui::children(&self.inner.seasons) {
                self.inner.seasons.remove(&child);
            }
        }
        self.inner.hero_title.set_text(name);
        if !self.inner.loaded_once.get() {
            self.inner.action.set_visible(false);
            self.inner.watched.set_visible(false);
        }

        let api = self.inner.api.clone();
        let session = api.snapshot();
        let id = series_id.to_string();
        let (tx, rx) = bounded(1);
        let join = runtime().spawn(async move {
            let result = fetch_series_data(&api, &session, &id, !preserve_episode_content).await;
            let _ = tx.send(result).await;
        });
        *self.inner.series_abort.borrow_mut() = Some(join.abort_handle());

        let inner_weak = Rc::downgrade(&self.inner);
        let id = series_id.to_string();
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else {
                return;
            };
            let Some(inner) = inner_weak.upgrade() else {
                return;
            };
            if !load.is_current(&inner.api) {
                return;
            }
            inner.loaded_once.set(true);
            let cache = match result {
                Ok(value) => value,
                Err(_) => {
                    inner.autoplay.set(false);
                    inner
                        .status
                        .set_text("Could not load this series. Reopen the page to retry.");
                    return;
                }
            };
            inner.apply_loaded_series(&id, cache, preserve_episode_content, &load, &inner_weak);
        });
    }
}

async fn fetch_series_data(
    api: &Api,
    session: &Session,
    id: &str,
    use_cache: bool,
) -> anyhow::Result<SeriesCache> {
    let scope = CacheScope::from_session(session);
    if use_cache {
        if let Some(scope) = scope.as_ref() {
            if let Some(mut cache) = cache::read_json::<SeriesCache>(scope, "series", &[id]).await {
                if cache.episodes.len() < cache.seasons.len() || cache.episodes.is_empty() {
                    let episodes = api.episodes(id, None).await?;
                    cache.episodes = episodes_by_season(episodes);
                    cache::write_json(scope, "series", &[id], cache.clone()).await;
                }
                return Ok(cache);
            }
        }
    }

    let (series, seasons, next_up, episodes) = tokio::try_join!(
        api.item(id, crate::api::FIELD_DETAIL),
        api.seasons(id),
        api.next_up(100),
        api.episodes(id, None),
    )?;
    let cache = SeriesCache {
        series,
        seasons,
        next_up,
        episodes: episodes_by_season(episodes),
    };
    if let Some(scope) = scope.as_ref() {
        cache::write_json(scope, "series", &[id], cache.clone()).await;
    }
    Ok(cache)
}

impl SeriesInner {
    fn apply_loaded_series(
        &self,
        series_id: &str,
        cache: SeriesCache,
        preserve_episode_content: bool,
        load: &super::media_page::PageLoad,
        self_weak: &Weak<SeriesInner>,
    ) {
        let SeriesCache {
            series,
            seasons,
            next_up,
            episodes: cached_episodes,
            ..
        } = cache;

        self.page.set_item(&self.api, &series);
        self.hero_title
            .set_text(series.name.as_deref().unwrap_or_default());
        self.hero_title.load_logo_for_item(&self.api, &series);

        let sub = series_subtitle(&series);
        self.subtitle.set_text(&sub);
        self.subtitle.set_visible(!sub.is_empty());

        let index = SeriesEpisodeIndex::from_loaded(&seasons, cached_episodes);
        self.populate_specs(&series, seasons.len(), index.len(), index.total_watched());

        let overview_text = series.overview.as_deref().unwrap_or("").trim();
        self.overview.set_text(overview_text);
        let tags_text = series_tags(&series);
        self.tags.set_text(&tags_text);
        self.tags.set_visible(!tags_text.is_empty());
        self.about_band
            .set_visible(!overview_text.is_empty() || !tags_text.is_empty());

        *self.episode_index.borrow_mut() = index;

        self.sync_watched_indicators();

        let next = next_up
            .iter()
            .find(|episode| episode.series_id.as_deref() == Some(series_id));
        let index_ref = self.episode_index.borrow();
        let fallback = if next.is_none() {
            index_ref.next_unwatched_or_first()
        } else {
            None
        };
        let selected = next.or(fallback.map(|(episode, _)| episode));
        self.configure_series_actions(
            &series,
            selected,
            fallback.is_some_and(|(_, rewatch)| rewatch),
        );
        drop(index_ref);

        if preserve_episode_content {
            return;
        }
        let next_season_id = next.and_then(|ep| ep.parent_id.clone());
        self.populate_season_buttons(&seasons, next_season_id.as_deref(), load, self_weak);
    }

    fn populate_specs(
        &self,
        series: &BaseItemDto,
        season_count: usize,
        total_episodes: usize,
        watched_episodes: usize,
    ) {
        let mut specs: Vec<(String, String)> = Vec::new();
        if let Some(studio) = series
            .studios
            .as_ref()
            .and_then(|s| s.first())
            .and_then(|s| s.name.as_deref())
            .filter(|s| !s.is_empty())
        {
            specs.push(("NETWORK".into(), studio.to_string()));
        }
        if let Some(year) = series.production_year {
            specs.push(("PREMIERED".into(), year.to_string()));
        }
        if let Some(rating) = series.community_rating {
            specs.push(("RATING".into(), format!("★ {rating:.1}")));
        }
        if season_count > 0 {
            specs.push(("SEASONS".into(), season_count.to_string()));
        }
        if total_episodes > 0 {
            specs.push(("EPISODES".into(), total_episodes.to_string()));
            specs.push((
                "PROGRESS".into(),
                if watched_episodes == total_episodes {
                    "Watched".to_string()
                } else {
                    format!("{watched_episodes} / {total_episodes}")
                },
            ));
        }
        if let Some(official) = series.official_rating.as_deref().filter(|r| !r.is_empty()) {
            specs.push(("CONTENT".into(), official.to_string()));
        }
        populate_spec_strip(&self.spec_strip, &specs);
    }

    fn sync_watched_indicators(&self) {
        let season_updates = self.episode_index.borrow().all_season_watched_states();
        let season_markers = self.season_indicators.borrow().clone();
        for (id, watched) in season_updates {
            if let Some(marker) = season_markers.get(&id) {
                marker.set_watched(watched);
            }
        }
        let active_summary = {
            let index = self.episode_index.borrow();
            self.episodes
                .sync_watched(|id| index.is_episode_watched(id));
            self.active_season_id
                .borrow()
                .as_deref()
                .and_then(|sid| index.season_watched_summary(sid))
        };
        if let Some((total, watched)) = active_summary {
            self.update_season_summary(total, watched);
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
            let episode_id = episode.id.clone().unwrap_or_default();
            let name = episode.name.clone().unwrap_or_default();
            *self.action_target.borrow_mut() = Some((episode_id.clone(), name.clone()));
            if self.autoplay.replace(false) {
                let play = self.play.borrow().clone();
                if let Some(play) = play {
                    play(episode_id, name, "Episode".into());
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
        seasons: &[BaseItemDto],
        next_season_id: Option<&str>,
        load: &super::media_page::PageLoad,
        self_weak: &Weak<SeriesInner>,
    ) {
        let mut first: Option<gtk::ToggleButton> = None;
        let mut selected: Option<gtk::ToggleButton> = None;
        self.seasons_band.set_visible(!seasons.is_empty());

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
            let is_watched = self
                .episode_index
                .borrow()
                .season_is_fully_watched(&season_id)
                .unwrap_or_else(|| fully_watched(season));
            let marker = WatchedIndicator::add_to_season(&frame, is_watched);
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
            let load = load.clone();
            button.connect_toggled(move |button| {
                if !button.is_active() {
                    return;
                }
                if let Some(inner) = weak.upgrade() {
                    if load.is_current(&inner.api) {
                        inner.render_episodes(&season_id);
                    }
                }
            });
            self.seasons.append(&frame);
        }

        if let Some(button) = selected.or(first) {
            button.set_active(true);
        } else {
            self.status.set_text("No seasons available.");
            self.status.set_visible(true);
            self.episodes.grid.set_visible(false);
        }
    }

    fn render_episodes(&self, season_id: &str) {
        let index = self.episode_index.borrow();
        let items = index.season_episodes(season_id);
        let empty = items.is_empty();
        let (total, watched) = index.season_watched_summary(season_id).unwrap_or((0, 0));
        self.episodes.set_episodes(items, |ep| index.is_watched(ep));
        drop(index);

        self.status.set_text("No episodes available.");
        self.status.set_visible(empty);
        self.episodes.grid.set_visible(!empty);
        *self.active_season_id.borrow_mut() = Some(season_id.to_string());
        self.update_season_summary(total, watched);
    }

    fn update_season_summary(&self, total: usize, watched: usize) {
        if total == 0 {
            self.episodes_summary.set_text("");
            self.episodes_summary.set_visible(false);
            return;
        }
        self.episodes_summary.set_text(&format!(
            "{total} {}  ·  {watched} watched",
            if total == 1 { "episode" } else { "episodes" }
        ));
        self.episodes_summary.set_visible(true);
    }

    fn handle_episode_watch_change(&self, episode_id: &str, watched: bool) {
        let (season_update, all_watched, next_target, active_summary) = {
            let mut index = self.episode_index.borrow_mut();
            let season_update = index.set_watched(episode_id, watched);
            let all_watched = index.all_watched();
            let next_target = index.next_unwatched_or_first().map(|(episode, _)| {
                (
                    episode.id.clone().unwrap_or_default(),
                    episode.name.clone().unwrap_or_default(),
                    card::episode_label(episode),
                )
            });
            let active_summary = self
                .active_season_id
                .borrow()
                .as_deref()
                .and_then(|sid| index.season_watched_summary(sid));
            (season_update, all_watched, next_target, active_summary)
        };

        let summary = active_summary.or_else(|| {
            let (total, w) = self.episodes.watched_summary();
            (total > 0).then_some((total, w))
        });
        if let Some((total, watched_count)) = summary {
            self.update_season_summary(total, watched_count);
        }

        if let Some((season_id, season_watched)) = season_update {
            if let Some(marker) = self.season_indicators.borrow().get(&season_id).cloned() {
                marker.set_watched(season_watched);
            }
        }

        set_watched_icon(&self.watched, all_watched);
        if let Some((id, name, ep_label)) = next_target {
            let label = if all_watched {
                "Rewatch".to_string()
            } else {
                format!("Next up: {ep_label}")
            };
            set_play_button_content(&self.action, &label);
            *self.action_target.borrow_mut() = Some((id, name));
            self.action.set_visible(true);
        }
    }
}

fn series_subtitle(series: &BaseItemDto) -> String {
    let mut parts = Vec::new();
    if let Some(studio) = series
        .studios
        .as_ref()
        .and_then(|s| s.first())
        .and_then(|s| s.name.as_deref())
        .filter(|s| !s.is_empty())
    {
        parts.push(studio.to_string());
    }
    if let Some(year) = series.production_year {
        parts.push(year.to_string());
    }
    if let Some(genres) = &series.genres {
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
    parts.join("  ·  ")
}

fn series_tags(series: &BaseItemDto) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(genres) = &series.genres {
        for g in genres.iter().filter(|g| !g.is_empty()).take(4) {
            parts.push(g.to_uppercase());
        }
    }
    if let Some(official) = series.official_rating.as_deref().filter(|r| !r.is_empty()) {
        parts.push(official.to_uppercase());
    }
    parts.join("   /   ")
}

pub async fn refresh_cached_series(api: &Api) {
    let (session, generation) = api.snapshot_with_generation();
    let Some(scope) = CacheScope::from_session(&session) else {
        return;
    };
    let cached_ids: Vec<String> = cache::list_json::<SeriesCache>(&scope, "series")
        .await
        .into_iter()
        .filter_map(|cache| cache.series.id)
        .filter(|id| !id.is_empty())
        .collect();

    if cached_ids.is_empty() || api.generation() != generation {
        return;
    }
    let Ok(next_up) = api.next_up(100).await else {
        return;
    };
    for id in cached_ids {
        if api.generation() != generation {
            break;
        }
        let result = tokio::try_join!(
            api.item(&id, crate::api::FIELD_DETAIL),
            api.seasons(&id),
            api.episodes(&id, None),
        );
        let Ok((series, seasons, episodes)) = result else {
            continue;
        };
        if api.generation() != generation {
            break;
        }
        let next_up = next_up
            .iter()
            .filter(|episode| episode.series_id.as_deref() == Some(&id))
            .cloned()
            .collect();
        let cache = SeriesCache {
            series,
            seasons,
            next_up,
            episodes: episodes_by_season(episodes),
        };
        cache::write_json(&scope, "series", &[&id], cache).await;
    }
}

fn episodes_by_season(episodes: Vec<BaseItemDto>) -> HashMap<String, Vec<BaseItemDto>> {
    let mut grouped = HashMap::new();
    for episode in episodes {
        if let Some(season_id) = episode
            .season_id
            .clone()
            .or_else(|| episode.parent_id.clone())
            .filter(|id| !id.is_empty())
        {
            grouped
                .entry(season_id)
                .or_insert_with(Vec::new)
                .push(episode);
        }
    }
    grouped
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
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://localhost", "test".into()));
        let view = SeriesView::new(api);
        set_play_button_content(&view.inner.action, "Play S1:E8");
        view.inner.action.set_visible(true);
        view.inner.watched.set_icon_name("view-reveal-symbolic");
        view.inner.watched.set_visible(true);
        view.inner
            .hero_title
            .set_text("A series with a long title that should fit the header");
        view.inner
            .overview
            .set_text(&"A longer series description. ".repeat(30));
        view.inner.about_band.set_visible(true);
        let window = gtk::Window::builder()
            .default_width(1300)
            .default_height(800)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        let scroller = view.inner.page.scroll.clone();
        assert_eq!(scroller.height(), view.widget.height());
        let wide = view.inner.overview.width();
        window.set_child(gtk::Widget::NONE);
        let narrow_container = adw::Clamp::new();
        narrow_container.set_maximum_size(420);
        narrow_container.set_tightening_threshold(420);
        narrow_container.set_child(Some(&view.widget));
        window.set_child(Some(&narrow_container));
        settle();
        narrow_container.allocate(window.width(), window.height(), -1, None);
        settle();
        let title_bounds = view
            .inner
            .hero_title
            .label()
            .compute_bounds(&view.widget)
            .unwrap();
        let action_bounds = view.inner.action.compute_bounds(&view.widget).unwrap();
        assert!(
            action_bounds.y() >= title_bounds.y() + title_bounds.height(),
            "title {title_bounds:?}, action {action_bounds:?}, width {}",
            view.widget.width()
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
    fn empty_series_keeps_compact_editorial_hero() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let view = SeriesView::new(api);
        view.inner.hero_title.set_text("Тед Лассо");
        view.inner
            .overview
            .set_text("Тренер по американскому футболу переезжает в Англию.");
        view.inner.about_band.set_visible(true);
        view.inner.action.set_visible(false);
        set_watched_icon(&view.inner.watched, true);
        view.inner.watched.set_visible(true);
        view.inner.status.set_text("No episodes available.");
        view.inner.status.set_visible(true);

        // Apply a deep crimson backdrop to verify dark-canvas polarity auto-switches.
        let crimson = glib::Bytes::from_owned([172u8, 34, 28, 255].repeat(320 * 180));
        let texture = gtk::gdk::MemoryTexture::new(
            320,
            180,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &crimson,
            320 * 4,
        );
        view.inner.page.set_test_backdrop(&texture.upcast());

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

        assert!(
            view.inner.page.widget.has_css_class("canvas-dark"),
            "deep crimson backdrop should activate dark editorial polarity"
        );
        let title_bounds = view
            .inner
            .hero_title
            .label()
            .compute_bounds(&view.widget)
            .unwrap();
        let about_bounds = view.inner.about_band.compute_bounds(&view.widget).unwrap();
        assert!(
            about_bounds.y() - title_bounds.y() < 320.0,
            "empty series hero inflated vertically: title={title_bounds:?}, about={about_bounds:?}"
        );
        window.close();
    }
}
