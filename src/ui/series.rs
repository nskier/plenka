use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use adw::prelude::*;
use async_channel::bounded;

use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::config::{cache_dir, cache_key, enforce_cache_limit, StoredConfig};
use crate::ui::media::{fully_watched, season_fully_watched, WatchedIndicator};
use crate::ui::media_page::{MediaPage, PageLayout};
use crate::ui::{card, runtime, set_play_button_content, Navigate, Play};

pub struct SeriesView {
    pub widget: gtk::Box,
    api: Api,
    page: MediaPage,
    title: gtk::Label,
    meta: gtk::Label,
    overview: gtk::Label,
    action: gtk::Button,
    watched: gtk::Button,
    watched_handler: Rc<RefCell<Option<glib::SignalHandlerId>>>,
    seasons: gtk::FlowBox,
    episodes: gtk::ListBox,
    status: gtk::Label,
    navigate: Rc<RefCell<Option<Navigate>>>,
    play: Rc<RefCell<Option<Play>>>,
    action_target: Rc<RefCell<Option<(String, String)>>>,
    autoplay: Rc<Cell<bool>>,
    generation: Rc<Cell<u64>>,
    indicators: Rc<RefCell<HashMap<String, WatchedIndicator>>>,
    episode_state: Rc<RefCell<Vec<BaseItemDto>>>,
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
struct SeriesCache {
    series: BaseItemDto,
    seasons: Vec<BaseItemDto>,
    next_up: Vec<BaseItemDto>,
    episodes: HashMap<String, Vec<BaseItemDto>>,
}

pub(super) fn header(title: &gtk::Label, action: &gtk::Button, watched: &gtk::Button) -> gtk::Box {
    let actions = adw::WrapBox::new();
    actions.set_child_spacing(10);
    actions.set_line_spacing(10);
    watched.add_css_class("circular");
    watched.set_valign(gtk::Align::Center);
    watched.set_size_request(48, 48);
    action.add_css_class("suggested-action");
    action.add_css_class("pill");
    action.set_valign(gtk::Align::Center);
    action.set_size_request(-1, 48);
    let control_height = gtk::SizeGroup::new(gtk::SizeGroupMode::Vertical);
    control_height.add_widget(action);
    control_height.add_widget(watched);
    let eye_frame = gtk::AspectFrame::new(0.5, 0.5, 1.0, false);
    eye_frame.set_child(Some(watched));
    eye_frame.set_valign(gtk::Align::Fill);
    actions.append(action);
    actions.append(&eye_frame);
    actions.set_halign(gtk::Align::Start);
    let bar = gtk::Box::new(gtk::Orientation::Vertical, 12);
    title.set_xalign(0.0);
    title.set_hexpand(true);
    title.set_wrap(true);
    title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    title.add_css_class("title-1");
    bar.append(title);
    bar.append(&actions);
    bar
}

fn section_heading(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.add_css_class("title-3");
    label.add_css_class("heading");
    label
}

pub(super) fn metadata(item: &BaseItemDto) -> String {
    let mut parts = Vec::new();
    if let Some(year) = item.production_year {
        parts.push(year.to_string());
    }
    if let Some(rating) = item.community_rating {
        parts.push(format!("★ {rating:.1}"));
    }
    if let Some(rating) = &item.official_rating {
        parts.push(rating.clone());
    }
    if let Some(genres) = &item.genres {
        if !genres.is_empty() {
            parts.push(genres.join(", "));
        }
    }
    parts.join("  ·  ")
}

pub(super) fn set_watched_icon(button: &gtk::Button, watched: bool) {
    button.set_icon_name(if watched {
        "view-conceal-symbolic"
    } else {
        "view-reveal-symbolic"
    });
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
        state.set(next);
        set_watched_icon(button, next);
        if let Some(on_change) = &on_change {
            on_change(next);
        }
        button.set_sensitive(false);
        let (tx, rx) = bounded(1);
        let api = api.clone();
        let id = id.clone();
        runtime().spawn(async move {
            let _ = tx.send(api.mark_watched(&id, next).await).await;
        });
        let button = button.clone();
        let state = state.clone();
        let on_change = on_change.clone();
        glib::spawn_future_local(async move {
            match rx.recv().await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    state.set(!next);
                    set_watched_icon(&button, !next);
                    if let Some(on_change) = on_change {
                        on_change(!next);
                    }
                    button.set_tooltip_text(Some("Could not update watched state"));
                }
                Err(_) => {}
            }
            button.set_sensitive(true);
        });
    });
    (state_ref, Some(handler))
}

impl SeriesView {
    pub fn new(api: Api) -> Self {
        let title = gtk::Label::new(None);
        let action = gtk::Button::new();
        action.set_visible(false);
        let navigate = Rc::new(RefCell::new(None::<Navigate>));
        let play = Rc::new(RefCell::new(None::<Play>));
        let action_target = Rc::new(RefCell::new(None::<(String, String)>));
        {
            let play = play.clone();
            let action_target = action_target.clone();
            action.connect_clicked(move |_| {
                if let (Some((id, name)), Some(play)) =
                    (action_target.borrow().clone(), play.borrow().clone())
                {
                    play(id, name, "Episode".into());
                }
            });
        }
        let watched = gtk::Button::new();
        watched.set_visible(false);
        let header = header(&title, &action, &watched);
        let meta = gtk::Label::new(None);
        meta.set_wrap(true);
        meta.set_xalign(0.0);
        meta.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        meta.add_css_class("dim-label");
        let overview = gtk::Label::new(None);
        overview.set_xalign(0.0);
        overview.set_wrap(true);
        overview.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        let seasons = gtk::FlowBox::new();
        seasons.set_column_spacing(6);
        seasons.set_row_spacing(6);
        seasons.set_max_children_per_line(4);
        seasons.set_min_children_per_line(1);
        seasons.set_homogeneous(true);
        seasons.set_selection_mode(gtk::SelectionMode::None);
        seasons.add_css_class("toolbar");
        let episodes = gtk::ListBox::new();
        episodes.set_selection_mode(gtk::SelectionMode::None);
        episodes.add_css_class("boxed-list");
        let status = gtk::Label::new(None);
        status.set_wrap(true);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 16);
        header.append(&meta);
        content.append(&section_heading("About"));
        content.append(&overview);
        content.append(&section_heading("Seasons"));
        content.append(&seasons);
        content.append(&status);
        content.append(&section_heading("Episodes"));
        content.append(&episodes);
        let page = MediaPage::new(&header, &content, PageLayout::Text);
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_vexpand(true);
        widget.append(&page.widget);
        Self {
            widget,
            api,
            page,
            title,
            meta,
            overview,
            action,
            watched,
            watched_handler: Rc::new(RefCell::new(None)),
            seasons,
            episodes,
            status,
            navigate,
            play,
            action_target,
            autoplay: Rc::new(Cell::new(false)),
            generation: Rc::new(Cell::new(0)),
            indicators: Rc::new(RefCell::new(HashMap::new())),
            episode_state: Rc::new(RefCell::new(Vec::new())),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.play.borrow_mut() = Some(cb);
    }

    pub fn load(&self, series_id: &str, name: &str) {
        self.load_internal(series_id, name, false);
    }

    pub fn load_and_play(&self, series_id: &str, name: &str) {
        self.autoplay.set(true);
        self.load_internal(series_id, name, false);
    }

    pub fn refresh(&self, series_id: &str, name: &str) {
        self.load_internal(series_id, name, true);
    }

    fn load_internal(&self, series_id: &str, name: &str, preserve_episode_content: bool) {
        let load = self.page.begin(&self.api, series_id);
        let initial_load = self.generation.get() == 0;
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.title.set_text(name);
        if !preserve_episode_content {
            self.indicators.borrow_mut().clear();
            self.status.set_text("Loading series…");
        }
        if initial_load {
            self.action.set_visible(false);
            self.watched.set_visible(false);
        }
        if !preserve_episode_content {
            for child in crate::ui::children(&self.seasons) {
                self.seasons.remove(&child);
            }
        }
        let api = self.api.clone();
        let id = series_id.to_string();
        let cached = (!preserve_episode_content)
            .then(|| load_series_cache(&api, &id))
            .flatten();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = if let Some(mut cache) = cached {
                if cache.episodes.len() < cache.seasons.len() {
                    match api.episodes(&id, None).await {
                        Ok(episodes) => {
                            cache.episodes = episodes_by_season(episodes);
                            save_series_cache(&api, &id, &cache);
                        }
                        Err(error) => {
                            let _ = tx.send(Err(error)).await;
                            return;
                        }
                    }
                }
                Ok(cache)
            } else {
                let result = tokio::try_join!(
                    api.item(&id, crate::api::FIELD_DETAIL),
                    api.seasons(&id),
                    api.next_up(100),
                    api.episodes(&id, None),
                )
                .map(|(series, seasons, next_up, episodes)| SeriesCache {
                    series,
                    seasons,
                    next_up,
                    episodes: episodes_by_season(episodes),
                });
                if let Ok(cache) = &result {
                    save_series_cache(&api, &id, cache);
                }
                result
            };
            let _ = tx.send(result).await;
        });
        let api = self.api.clone();
        let title = self.title.clone();
        let meta = self.meta.clone();
        let overview = self.overview.clone();
        let action = self.action.clone();
        let watched = self.watched.clone();
        let watched_handler = self.watched_handler.clone();
        let action_target = self.action_target.clone();
        let seasons_box = self.seasons.clone();
        let episodes = self.episodes.clone();
        let status = self.status.clone();
        let navigate = self.navigate.borrow().clone();
        let play = self.play.borrow().clone();
        let autoplay = self.autoplay.clone();
        let current = self.generation.clone();
        let id = series_id.to_string();
        let episode_state = self.episode_state.clone();
        let indicators = self.indicators.clone();
        let page = self.page.clone();
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else {
                return;
            };
            if current.get() != generation || !load.is_current(&api) {
                return;
            }
            let SeriesCache {
                series,
                seasons,
                next_up,
                episodes: cached_episodes,
            } = match result {
                Ok(value) => value,
                Err(_) => {
                    autoplay.set(false);
                    status.set_text("Could not load this series. Reopen the page to retry.");
                    return;
                }
            };
            page.set_item(&api, &series);
            title.set_text(series.name.as_deref().unwrap_or_default());
            meta.set_text(&metadata(&series));
            overview.set_text(series.overview.as_deref().unwrap_or_default());
            let next = next_up
                .iter()
                .find(|episode| episode.series_id.as_deref() == Some(&id));
            *episode_state.borrow_mut() = cached_episodes
                .values()
                .flatten()
                .cloned()
                .collect::<Vec<_>>();
            {
                let markers = indicators.borrow();
                let episodes = episode_state.borrow();
                for season in &seasons {
                    if let Some(marker) = season.id.as_ref().and_then(|id| markers.get(id)) {
                        marker.set_watched(season_fully_watched(season, &episodes));
                    }
                }
                for episode in episodes.iter() {
                    if let Some(marker) = episode.id.as_ref().and_then(|id| markers.get(id)) {
                        marker.set_watched(fully_watched(episode));
                    }
                }
            }
            let fallback = if next.is_none() {
                let mut episodes = episode_state.borrow().clone();
                if episodes.is_empty() {
                    let (episode_tx, episode_rx) = bounded(1);
                    let episode_api = api.clone();
                    let episode_id = id.clone();
                    runtime().spawn(async move {
                        let _ = episode_tx
                            .send(episode_api.episodes(&episode_id, None).await)
                            .await;
                    });
                    episodes = episode_rx
                        .recv()
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default();
                }
                if current.get() != generation || !load.is_current(&api) {
                    return;
                }
                episodes.sort_by_key(|episode| {
                    (
                        episode.parent_index_number.unwrap_or(0),
                        episode.index_number.unwrap_or(0),
                    )
                });
                let first_unwatched = episodes.iter().find(|episode| {
                    !episode
                        .user_data
                        .as_ref()
                        .and_then(|user_data| user_data.played)
                        .unwrap_or(false)
                });
                first_unwatched
                    .cloned()
                    .map(|episode| (episode, false))
                    .or_else(|| episodes.into_iter().next().map(|episode| (episode, true)))
            } else {
                None
            };
            let selected = next.or(fallback.as_ref().map(|(episode, _)| episode));
            let next_label =
                selected.map(|episode| format!("Next up: {}", card::episode_label(episode)));
            let action_for_watch = action.clone();
            let watch_change: Rc<dyn Fn(bool)> = Rc::new(move |is_watched| {
                if is_watched {
                    set_play_button_content(&action_for_watch, "Rewatch");
                } else if let Some(label) = &next_label {
                    set_play_button_content(&action_for_watch, label);
                }
            });
            if let Some(handler) = watched_handler.borrow_mut().take() {
                watched.disconnect(handler);
            }
            let (_, handler) =
                configure_watched_button_with_change(&watched, &api, &series, Some(watch_change));
            *watched_handler.borrow_mut() = handler;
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
                if fallback.as_ref().is_some_and(|(_, rewatch)| *rewatch) {
                    set_play_button_content(&action, "Rewatch");
                } else if has_progress {
                    set_play_button_content(
                        &action,
                        &format!("Resume: {}", card::episode_label(episode)),
                    );
                } else {
                    set_play_button_content(
                        &action,
                        &format!("Next up: {}", card::episode_label(episode)),
                    );
                }
                action.set_visible(true);
                let episode_id = episode.id.clone().unwrap_or_default();
                let name = episode.name.clone().unwrap_or_default();
                *action_target.borrow_mut() = Some((episode_id.clone(), name.clone()));
                if autoplay.replace(false) {
                    if let Some(play) = &play {
                        play(episode_id, name, "Episode".into());
                    }
                }
            } else {
                autoplay.set(false);
            }
            if preserve_episode_content {
                return;
            }
            let request = Rc::new(Cell::new(0u64));
            let mut first: Option<gtk::ToggleButton> = None;
            let mut selected = None;
            for season in seasons {
                let Some(season_id) = season.id.clone().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let button =
                    gtk::ToggleButton::with_label(season.name.as_deref().unwrap_or("Season"));
                if let Some(label) = button.child().and_then(|child| child.downcast::<gtk::Label>().ok()) {
                    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    label.set_width_chars(1);
                    label.set_max_width_chars(24);
                }
                let frame = gtk::Overlay::new();
                frame.set_child(Some(&button));
                let marker = WatchedIndicator::add_to_season(
                    &frame,
                    season_fully_watched(&season, &episode_state.borrow()),
                );
                indicators.borrow_mut().insert(season_id.clone(), marker);
                if let Some(first) = &first {
                    button.set_group(Some(first));
                }
                if first.is_none() {
                    first = Some(button.clone());
                }
                if next.and_then(|ep| ep.parent_id.as_deref()) == Some(&season_id) {
                    selected = Some(button.clone());
                }
                let api = api.clone();
                let id = id.clone();
                let episodes = episodes.clone();
                let status = status.clone();
                let navigate = navigate.clone();
                let request = request.clone();
                let action = action.clone();
                let watched = watched.clone();
                let action_target = action_target.clone();
                let episode_state = episode_state.clone();
                let indicators = indicators.clone();
                button.connect_toggled(move |button| {
                    if !button.is_active() {
                        return;
                    }
                    let serial = request.get().wrapping_add(1);
                    request.set(serial);
                    for child in crate::ui::children(&episodes) {
                        episodes.remove(&child);
                    }
                    status.set_text("Loading episodes…");
                    status.set_visible(true);
                    if let Some(items) = load_series_episodes(&api, &id, &season_id) {
                        render_episodes(
                            &api,
                            &episodes,
                            &status,
                            items,
                            navigate.clone(),
                            &action,
                            &watched,
                            &action_target,
                            &episode_state,
                            &indicators,
                        );
                        return;
                    }
                    let (tx, rx) = bounded(1);
                    let api_task = api.clone();
                    let id = id.clone();
                    let season_id = season_id.clone();
                    runtime().spawn(async move {
                        let result = api_task.episodes(&id, Some(&season_id)).await;
                        if let Ok(items) = &result {
                            save_series_episodes(&api_task, &id, &season_id, items);
                        }
                        let _ = tx.send(result).await;
                    });
                    let api = api.clone();
                    let episodes = episodes.clone();
                    let status = status.clone();
                    let navigate = navigate.clone();
                    let request = request.clone();
                    let action = action.clone();
                    let watched = watched.clone();
                    let action_target = action_target.clone();
                    let episode_state = episode_state.clone();
                    let indicators = indicators.clone();
                    glib::spawn_future_local(async move {
                        let Ok(result) = rx.recv().await else {
                            return;
                        };
                        if request.get() != serial {
                            return;
                        }
                        match result {
                            Ok(mut items) => {
                                render_episodes(
                                    &api,
                                    &episodes,
                                    &status,
                                    std::mem::take(&mut items),
                                    navigate.clone(),
                                    &action,
                                    &watched,
                                    &action_target,
                                    &episode_state,
                                    &indicators,
                                );
                            }
                            Err(_) => status.set_text(
                                "Could not load episodes. Select another season and try again.",
                            ),
                        }
                    });
                });
                seasons_box.append(&frame);
            }
            if let Some(button) = selected.or(first) {
                button.set_active(true);
            } else {
                status.set_text("No seasons available.");
            }
        });
    }
}

fn series_cache_path(api: &Api, series_id: &str) -> std::path::PathBuf {
    let session = api.snapshot();
    cache_dir().join("series").join(format!(
        "{}.json",
        cache_key(&[
            &session.base_url,
            session.user_id.as_deref().unwrap_or_default(),
            series_id,
        ])
    ))
}

fn load_series_cache(api: &Api, series_id: &str) -> Option<SeriesCache> {
    let bytes = std::fs::read(series_cache_path(api, series_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub async fn refresh_cached_series(api: &Api) {
    let Ok(entries) = std::fs::read_dir(cache_dir().join("series")) else {
        return;
    };
    let cached_ids = entries
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<SeriesCache>(&bytes).ok())
        .filter_map(|cache| cache.series.id)
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    let Ok(next_up) = api.next_up(100).await else {
        return;
    };
    for id in cached_ids {
        let result = tokio::try_join!(
            api.item(&id, crate::api::FIELD_DETAIL),
            api.seasons(&id),
            api.episodes(&id, None),
        );
        let Ok((series, seasons, episodes)) = result else {
            continue;
        };
        let next_up = next_up
            .iter()
            .filter(|episode| episode.series_id.as_deref() == Some(&id))
            .cloned()
            .collect();
        save_series_cache(
            api,
            &id,
            &SeriesCache {
                series,
                seasons,
                next_up,
                episodes: episodes_by_season(episodes),
            },
        );
    }
}

fn save_series_cache(api: &Api, series_id: &str, cache: &SeriesCache) {
    let path = series_cache_path(api, series_id);
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = std::fs::create_dir_all(parent);
    if let Ok(bytes) = serde_json::to_vec(cache) {
        let _ = std::fs::write(path, bytes);
        enforce_cache_limit(StoredConfig::load().cache_size_mb);
    }
}

fn load_series_episodes(api: &Api, series_id: &str, season_id: &str) -> Option<Vec<BaseItemDto>> {
    load_series_cache(api, series_id)?
        .episodes
        .get(season_id)
        .cloned()
}

fn save_series_episodes(api: &Api, series_id: &str, season_id: &str, episodes: &[BaseItemDto]) {
    let Some(mut cache) = load_series_cache(api, series_id) else {
        return;
    };
    cache
        .episodes
        .insert(season_id.to_string(), episodes.to_vec());
    save_series_cache(api, series_id, &cache);
}

fn episodes_by_season(episodes: Vec<BaseItemDto>) -> HashMap<String, Vec<BaseItemDto>> {
    let mut grouped = HashMap::new();
    for episode in episodes {
        if let Some(season_id) = episode.parent_id.clone().filter(|id| !id.is_empty()) {
            grouped
                .entry(season_id)
                .or_insert_with(Vec::new)
                .push(episode);
        }
    }
    grouped
}

fn render_episodes(
    api: &Api,
    episodes_list: &gtk::ListBox,
    status: &gtk::Label,
    mut items: Vec<BaseItemDto>,
    navigate: Option<Navigate>,
    action: &gtk::Button,
    series_watched: &gtk::Button,
    action_target: &Rc<RefCell<Option<(String, String)>>>,
    episode_state: &Rc<RefCell<Vec<BaseItemDto>>>,
    indicators: &Rc<RefCell<HashMap<String, WatchedIndicator>>>,
) {
    items.sort_by_key(|episode| episode.index_number.unwrap_or(0));
    status.set_text("No episodes available.");
    status.set_visible(items.is_empty());
    let image_width = super::season::episode_image_width(&items);
    let image_aspect_ratio = super::season::episode_image_aspect_ratio(&items);
    let on_watch_change: Rc<dyn Fn(String, bool)> = {
        let action = action.clone();
        let series_watched = series_watched.clone();
        let action_target = action_target.clone();
        let episode_state = episode_state.clone();
        let indicators = indicators.clone();
        Rc::new(move |id, watched| {
            let mut episodes = episode_state.borrow_mut();
            if let Some(episode) = episodes
                .iter_mut()
                .find(|episode| episode.id.as_deref() == Some(&id))
            {
                episode.user_data.get_or_insert_default().played = Some(watched);
            }
            for (season_id, marker) in indicators.borrow().iter() {
                let mut season = episodes
                    .iter()
                    .filter(|episode| {
                        episode
                            .season_id
                            .as_deref()
                            .or(episode.parent_id.as_deref())
                            == Some(season_id)
                    })
                    .peekable();
                if season.peek().is_some() {
                    marker.set_watched(season.all(fully_watched));
                }
            }
            episodes.sort_by_key(|episode| {
                (
                    episode.parent_index_number.unwrap_or(0),
                    episode.index_number.unwrap_or(0),
                )
            });
            let all_watched = !episodes.is_empty()
                && episodes.iter().all(|episode| {
                    episode
                        .user_data
                        .as_ref()
                        .and_then(|data| data.played)
                        .unwrap_or(false)
                });
            set_watched_icon(&series_watched, all_watched);
            let selected = episodes
                .iter()
                .find(|episode| {
                    !episode
                        .user_data
                        .as_ref()
                        .and_then(|data| data.played)
                        .unwrap_or(false)
                })
                .or_else(|| episodes.first());
            if let Some(episode) = selected {
                let label = if all_watched {
                    "Rewatch".to_string()
                } else {
                    format!("Next up: {}", card::episode_label(episode))
                };
                set_play_button_content(&action, &label);
                *action_target.borrow_mut() = Some((
                    episode.id.clone().unwrap_or_default(),
                    episode.name.clone().unwrap_or_default(),
                ));
                action.set_visible(true);
            }
        })
    };
    for item in items {
        let indicator = WatchedIndicator::new(fully_watched(&item));
        if let Some(id) = &item.id {
            indicators
                .borrow_mut()
                .insert(id.clone(), indicator.clone());
        }
        episodes_list.append(&super::season::episode_row(
            api,
            &item,
            navigate.clone(),
            image_width,
            image_aspect_ratio,
            Some(on_watch_change.clone()),
            Some(indicator),
        ));
    }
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
        set_play_button_content(&view.action, "Play S1:E8");
        view.action.set_visible(true);
        view.watched.set_icon_name("view-reveal-symbolic");
        view.watched.set_visible(true);
        view.title
            .set_text("A series with a long title that should fit the header");
        view.overview
            .set_text(&"A longer series description. ".repeat(30));
        let window = gtk::Window::builder()
            .default_width(1300)
            .default_height(800)
            .child(&view.widget)
            .build();
        window.present();
        settle();
        let scroller = view
            .widget
            .first_child()
            .unwrap()
            .downcast::<gtk::ScrolledWindow>()
            .unwrap();
        assert_eq!(scroller.height(), view.widget.height());
        assert!(view.overview.width() <= 690);
        let wide = view.overview.width();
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
        let title_bounds = view.title.compute_bounds(&view.widget).unwrap();
        let action_bounds = view.action.compute_bounds(&view.widget).unwrap();
        assert!(
            action_bounds.y() >= title_bounds.y() + title_bounds.height(),
            "title {title_bounds:?}, action {action_bounds:?}, width {}",
            view.widget.width()
        );
        assert_eq!(view.title.ellipsize(), gtk::pango::EllipsizeMode::None);
        let watched_bounds = view.watched.compute_bounds(&view.widget).unwrap();
        assert_eq!(watched_bounds.width(), watched_bounds.height());
        assert_eq!(watched_bounds.height(), action_bounds.height());
        assert!(
            view.overview.width() < wide,
            "content: {}, previous: {wide}, window: {}",
            view.overview.width(),
            window.width()
        );
        assert_eq!(
            scroller.hadjustment().upper(),
            scroller.hadjustment().page_size()
        );
        window.close();
    }
}
