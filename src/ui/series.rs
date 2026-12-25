use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use adw::{glib, gtk, gtk::prelude::*};
use async_channel::bounded;
use tokio::task::AbortHandle;

use crate::api::models::{jellyfin_ids_equal, BaseItemDto, UserDataChangeItem};
use crate::api::{Api, Session};
use crate::ui::cache::{self, CacheScope};
use crate::ui::detail::DetailSeed;
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::media::{fully_watched, season_fully_watched, WatchedIndicator};
use crate::ui::{card, runtime, set_play_button_content, Navigate, Play};

#[derive(Clone, Debug, Default)]
struct SeriesMetadataCache {
    series: BaseItemDto,
    seasons: Vec<BaseItemDto>,
    next_up: Option<BaseItemDto>,
    revision: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct LoadedSeriesData {
    pub series: BaseItemDto,
    pub seasons: Vec<BaseItemDto>,
    pub next_up: Option<BaseItemDto>,
    pub active_season_id: Option<String>,
    pub active_episodes: Vec<BaseItemDto>,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeriesProgress {
    pub watched: usize,
    pub total: usize,
}

#[derive(Clone, Default)]
pub(crate) struct SeriesState {
    pub series_id: String,
    pub series: Option<BaseItemDto>,
    pub seasons: Vec<BaseItemDto>,
    pub next_up: Option<BaseItemDto>,
    pub loaded_seasons: HashMap<String, Vec<BaseItemDto>>,
    pub active_season_id: Option<String>,
    pub active_episode_ids: Vec<String>,
    pub revision: u64,
}

impl SeriesState {
    fn reset(&mut self, series_id: &str) {
        self.series_id = series_id.to_string();
        self.loaded_seasons.clear();
        self.active_season_id = None;
        self.active_episode_ids.clear();
    }

    fn apply_loaded(&mut self, data: LoadedSeriesData) -> (Option<String>, Vec<BaseItemDto>) {
        self.revision = data.revision;
        self.loaded_seasons.clear();
        if let Some(id) = data.active_season_id.as_ref() {
            self.loaded_seasons
                .insert(id.clone(), data.active_episodes.clone());
        }
        self.series = Some(data.series);
        self.seasons = data.seasons;
        self.next_up = data.next_up;
        (data.active_season_id, data.active_episodes)
    }

    fn season_watched(&self, season: &BaseItemDto) -> bool {
        season
            .id
            .as_deref()
            .and_then(|id| self.loaded_seasons.get(id))
            .map_or_else(
                || fully_watched(season),
                |eps| season_fully_watched(season, eps),
            )
    }

    fn active_episodes(&self) -> &[BaseItemDto] {
        self.active_season_id
            .as_deref()
            .and_then(|id| self.loaded_seasons.get(id))
            .map_or(&[], Vec::as_slice)
    }

    pub fn progress(&self) -> Option<SeriesProgress> {
        let series = self.series.as_ref()?;
        if let Some(total) = series.recursive_item_count.filter(|&c| c > 0) {
            let total = total as usize;
            let watched = match series.user_data.as_ref() {
                Some(u) if u.unplayed_item_count.is_some() => {
                    total.saturating_sub(u.unplayed_item_count.unwrap().max(0) as usize)
                }
                Some(u) if u.played == Some(true) => total,
                _ => 0,
            };
            return Some(SeriesProgress { watched, total });
        }
        let (mut watched, mut total) = (0usize, 0usize);
        for s in &self.seasons {
            if let Some(eps) =
                s.id.as_deref()
                    .and_then(|id| self.loaded_seasons.get(id))
                    .filter(|e| !e.is_empty())
            {
                watched += eps.iter().filter(|e| fully_watched(e)).count();
                total += eps.len();
            } else if let Some(n) = s.child_count.or(s.recursive_item_count).filter(|&c| c > 0) {
                let n = n as usize;
                total += n;
                watched += if fully_watched(s) {
                    n
                } else {
                    s.user_data
                        .as_ref()
                        .and_then(|u| u.unplayed_item_count)
                        .map_or(0, |u| n.saturating_sub(u.max(0) as usize))
                };
            } else if s.child_count != Some(0) {
                return None;
            }
        }
        (total > 0).then_some(SeriesProgress { watched, total })
    }

    pub fn all_watched(&self) -> bool {
        if let Some(p) = self.progress() {
            return p.total > 0 && p.watched >= p.total;
        }
        if !self.seasons.is_empty() {
            return self.seasons.iter().all(|s| self.season_watched(s));
        }
        self.series.as_ref().is_some_and(fully_watched)
    }

    pub fn action_target(&self) -> Option<(BaseItemDto, bool)> {
        let all_watched = self.all_watched();
        if !all_watched {
            if let Some(next) = self.next_up.as_ref().filter(|e| !fully_watched(e)) {
                return Some((next.clone(), false));
            }
            if let Some(ep) = self.active_episodes().iter().find(|e| !fully_watched(e)) {
                return Some((ep.clone(), false));
            }
            let mut unwatched: Vec<&BaseItemDto> = self
                .loaded_seasons
                .values()
                .flatten()
                .filter(|e| !fully_watched(e))
                .collect();
            unwatched.sort_by_key(|e| {
                (
                    e.parent_index_number.unwrap_or(0),
                    e.index_number.unwrap_or(0),
                )
            });
            return unwatched.first().map(|e| ((*e).clone(), false));
        }
        let mut loaded: Vec<&BaseItemDto> = self.loaded_seasons.values().flatten().collect();
        loaded.sort_by_key(|e| {
            (
                e.parent_index_number.unwrap_or(0),
                e.index_number.unwrap_or(0),
            )
        });
        loaded
            .first()
            .map(|e| ((*e).clone(), true))
            .or_else(|| self.next_up.clone().map(|e| (e, true)))
    }

    fn first_unloaded_unplayed_season_id(&self) -> Option<String> {
        let pick = |skip_specials: bool| {
            self.seasons
                .iter()
                .filter_map(|s| {
                    let id = s.id.as_deref().filter(|id| !id.is_empty())?;
                    let ok = !self.loaded_seasons.contains_key(id)
                        && season_has_unplayed(s)
                        && (!skip_specials || s.index_number != Some(0));
                    ok.then(|| id.to_string())
                })
                .next()
        };
        pick(true).or_else(|| pick(false))
    }

    fn adjacent_season_ids(&self) -> Vec<String> {
        let Some(active) = self.active_season_id.as_deref() else {
            return Vec::new();
        };
        let Some(idx) = self
            .seasons
            .iter()
            .position(|s| s.id.as_deref() == Some(active))
        else {
            return Vec::new();
        };
        [idx.checked_add(1), idx.checked_sub(1)]
            .into_iter()
            .flatten()
            .filter_map(|i| self.seasons.get(i))
            .filter_map(|s| s.id.as_deref().filter(|id| !id.is_empty()))
            .filter(|id| !self.loaded_seasons.contains_key(*id))
            .map(str::to_string)
            .collect()
    }

    fn restore_from_snapshot(&mut self, mut snapshot: SeriesState) -> Vec<String> {
        snapshot.active_season_id = self.active_season_id.clone();
        snapshot.active_episode_ids = self.active_episode_ids.clone();
        snapshot.revision = next_cache_revision();
        let keys = snapshot.loaded_seasons.keys().cloned().collect();
        *self = snapshot;
        keys
    }

    pub fn toggle_episode_watched(&mut self, episode_id: &str, watched: bool) -> Option<String> {
        let (mut modified, mut delta, mut updated_ep) = (None, 0i64, None);
        for (sid, eps) in &mut self.loaded_seasons {
            if let Some(ep) = eps.iter_mut().find(|e| e.id.as_deref() == Some(episode_id)) {
                delta = i64::from(fully_watched(ep)) - i64::from(watched);
                let data = ep.user_data.get_or_insert_default();
                data.played = Some(watched);
                if watched {
                    data.played_percentage = Some(100.0);
                    data.playback_position_ticks = Some(0);
                }
                updated_ep = Some(ep.clone());
                modified = Some(sid.clone());
                break;
            }
        }
        if let Some(next) = self
            .next_up
            .as_mut()
            .filter(|e| e.id.as_deref() == Some(episode_id))
        {
            next.user_data.get_or_insert_default().played = Some(watched);
        } else if !watched {
            if let Some(ep) = updated_ep {
                let key = |e: &BaseItemDto| {
                    (
                        e.parent_index_number.unwrap_or(0),
                        e.index_number.unwrap_or(0),
                    )
                };
                if self
                    .next_up
                    .as_ref()
                    .is_none_or(|n| fully_watched(n) || key(&ep) <= key(n))
                {
                    self.next_up = Some(ep);
                }
            }
        }
        if let Some(sid) = modified.as_deref() {
            if let Some(eps) = self.loaded_seasons.get(sid) {
                let unplayed = eps.iter().filter(|e| !fully_watched(e)).count() as i64;
                if let Some(s) = self
                    .seasons
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(sid))
                {
                    let data = s.user_data.get_or_insert_default();
                    data.played = Some(!eps.is_empty() && unplayed == 0);
                    data.unplayed_item_count = Some(unplayed);
                }
            }
        }
        if let (Some(series), true) = (self.series.as_mut(), delta != 0) {
            let total = series
                .recursive_item_count
                .filter(|&c| c > 0)
                .unwrap_or(i64::MAX);
            let data = series.user_data.get_or_insert_default();
            if let Some(cur) = data.unplayed_item_count {
                let next = (cur + delta).clamp(0, total);
                data.unplayed_item_count = Some(next);
                data.played = Some(next == 0 && total > 0);
            } else if delta > 0 {
                if data.played == Some(true) {
                    data.unplayed_item_count = Some(delta.min(total));
                }
                data.played = Some(false);
            }
        }
        modified
    }

    pub fn toggle_series_watched(&mut self, watched: bool) {
        self.revision = next_cache_revision();
        let mark = |item: &mut BaseItemDto, total: Option<i64>| {
            let data = item.user_data.get_or_insert_default();
            data.played = Some(watched);
            data.unplayed_item_count = if watched { Some(0) } else { total };
        };
        if let Some(series) = self.series.as_mut() {
            let total = series.recursive_item_count.filter(|&c| c > 0);
            mark(series, total);
        }
        for s in &mut self.seasons {
            let total =
                s.id.as_deref()
                    .and_then(|id| self.loaded_seasons.get(id))
                    .map(|eps| eps.len() as i64)
                    .or(s.child_count)
                    .or(s.recursive_item_count)
                    .filter(|&c| c > 0);
            mark(s, total);
        }
        for ep in self.loaded_seasons.values_mut().flatten() {
            let data = ep.user_data.get_or_insert_default();
            data.played = Some(watched);
            data.played_percentage = watched.then_some(100.0);
            data.playback_position_ticks = Some(0);
        }
        if let Some(next) = self.next_up.as_mut() {
            next.user_data.get_or_insert_default().played = Some(watched);
        }
    }

    pub fn episode_seed(&self, episode_id: &str) -> Option<DetailSeed> {
        let item = self
            .loaded_seasons
            .values()
            .flatten()
            .find(|ep| {
                ep.id
                    .as_deref()
                    .is_some_and(|id| jellyfin_ids_equal(id, episode_id))
            })?
            .clone();
        let sid = item
            .season_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| item.parent_id.as_deref().filter(|s| !s.is_empty()));
        let season = sid.and_then(|sid| {
            let eps = self
                .loaded_seasons
                .iter()
                .find(|(id, _)| jellyfin_ids_equal(id, sid))
                .map(|(_, eps)| eps.clone())?;
            let name = self
                .seasons
                .iter()
                .find(|s| {
                    s.id.as_deref()
                        .is_some_and(|id| jellyfin_ids_equal(id, sid))
                })
                .and_then(|s| s.name.clone());
            Some((sid.to_string(), name, eps))
        });
        Some(DetailSeed {
            item: Some(item),
            season,
        })
    }

    pub fn apply_user_data_updates(&mut self, updates: &[UserDataChangeItem]) -> (bool, bool) {
        let mut matched_ep = false;
        for ep in self.loaded_seasons.values_mut().flatten() {
            if let Some(id) = ep.id.as_deref() {
                if let Some(delta) = updates.iter().find(|u| jellyfin_ids_equal(&u.item_id, id)) {
                    ep.user_data = Some(delta.user_data.clone());
                    matched_ep = true;
                }
            }
        }
        if let Some(next) = self.next_up.as_mut() {
            if let Some(id) = next.id.as_deref() {
                if let Some(delta) = updates.iter().find(|u| jellyfin_ids_equal(&u.item_id, id)) {
                    next.user_data = Some(delta.user_data.clone());
                    matched_ep = true;
                }
            }
        }
        let matched_series = !self.series_id.is_empty()
            && updates
                .iter()
                .any(|u| jellyfin_ids_equal(&u.item_id, &self.series_id));
        (matched_ep, matched_series)
    }

    fn persist_cache(&self, api: &Api, season_ids: &[String]) {
        let Some(series) = self.series.clone().filter(|_| !self.series_id.is_empty()) else {
            return;
        };
        let (session, generation) = api.snapshot_with_generation();
        let Some(scope) = CacheScope::from_session(&session) else {
            return;
        };
        let meta = SeriesMetadataCache {
            series,
            seasons: self.seasons.clone(),
            next_up: self.next_up.clone(),
            revision: self.revision,
        };
        let seasons: Vec<_> = season_ids
            .iter()
            .filter_map(|id| {
                self.loaded_seasons
                    .get(id)
                    .cloned()
                    .map(|e| (id.clone(), e))
            })
            .collect();
        let (series_id, api) = (self.series_id.clone(), api.clone());
        runtime().spawn(async move {
            if api.generation() != generation {
                return;
            }
            save_series_meta_cache(&scope, &series_id, meta).await;
            for (sid, episodes) in seasons {
                if api.generation() != generation {
                    return;
                }
                save_season_episodes_cache(&scope, &sid, episodes).await;
            }
        });
    }
}

pub(crate) fn set_watched_icon(button: &gtk::Button, watched: bool, active_class: &str) {
    button.set_icon_name(if watched {
        "view-conceal-symbolic"
    } else {
        "view-reveal-symbolic"
    });
    if watched {
        button.add_css_class(active_class);
    } else {
        button.remove_css_class(active_class);
    }
    button.set_tooltip_text(Some(if watched {
        "Mark as unwatched"
    } else {
        "Mark as watched"
    }));
}

pub(crate) fn configure_watched_button(
    button: &gtk::Button,
    api: &Api,
    item: &BaseItemDto,
    active_class: &'static str,
    on_change: Option<Rc<dyn Fn(bool)>>,
    on_finish: Option<Rc<dyn Fn(bool)>>,
) -> (Rc<Cell<bool>>, Option<glib::SignalHandlerId>) {
    let watched = fully_watched(item);
    let state = Rc::new(Cell::new(watched));
    let Some(id) = item.id.clone().filter(|id| !id.is_empty()) else {
        button.set_visible(false);
        return (state, None);
    };
    set_watched_icon(button, watched, active_class);
    button.set_visible(true);
    button.set_sensitive(true);
    let state_ref = state.clone();
    let api = api.clone();
    let handler = button.connect_clicked(move |button| {
        let next = !state.get();
        let generation = api.generation();
        state.set(next);
        set_watched_icon(button, next, active_class);
        if let Some(on_change) = &on_change {
            on_change(next);
        }
        button.set_sensitive(false);

        let (tx, rx) = bounded(1);
        let (api_task, id) = (api.clone(), id.clone());
        runtime().spawn(async move {
            let (session, cur_gen) = api_task.snapshot_with_generation();
            let result = if cur_gen != generation {
                Err(anyhow::anyhow!("session changed"))
            } else {
                match api_task.mark_watched(&id, next).await {
                    Ok(user_data) => {
                        if api_task.generation() == generation {
                            if let Some(scope) = CacheScope::from_session(&session) {
                                let (item_id, ud) = (id.clone(), user_data);
                                let _ = cache::with_store(move |s| {
                                    s.apply_user_data_updates(&scope, &[(item_id, ud)])
                                })
                                .await;
                            }
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            };
            let _ = tx.send(result).await;
        });

        let (api_main, button, state) = (api.clone(), button.clone(), state.clone());
        let (on_change, on_finish) = (on_change.clone(), on_finish.clone());
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else { return };
            if api_main.generation() != generation {
                return;
            }
            let ok = result.is_ok();
            if !ok {
                state.set(!next);
                set_watched_icon(&button, !next, active_class);
                if on_finish.is_none() {
                    if let Some(on_change) = on_change {
                        on_change(!next);
                    }
                }
            }
            if let Some(on_finish) = on_finish {
                on_finish(ok);
            }
            if !ok {
                button.set_tooltip_text(Some("Could not update watched state"));
            }
            button.set_sensitive(true);
        });
    });
    (state_ref, Some(handler))
}

pub(crate) struct SeriesCommonWidgets {
    pub action: gtk::Button,
    pub watched: gtk::Button,
    pub seasons_section: gtk::Box,
    pub seasons: adw::WrapBox,
    pub episodes_summary: gtk::Label,
    pub episodes_widget: gtk::Widget,
    pub status: gtk::Label,
    pub hide_empty_summary: bool,
}

pub(crate) trait SeriesHost: 'static {
    type Load: Clone + 'static;
    const WATCHED_ACTIVE_CLASS: &'static str;
    fn begin_load(&self, api: &Api, series_id: &str) -> Self::Load;
    fn is_current(&self, load: &Self::Load, api: &Api) -> bool;
    fn set_title(&self, name: &str);
    fn reset_header(&self);
    fn apply_header(
        &self,
        api: &Api,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    );
    fn update_progress(
        &self,
        series: &BaseItemDto,
        season_count: usize,
        progress: Option<SeriesProgress>,
    );
    fn clear_episodes(&self);
    fn render_episodes(
        &self,
        api: &Api,
        items: Vec<BaseItemDto>,
        navigate: Option<Navigate>,
        on_watch_change: Rc<dyn Fn(String, bool)>,
        indicators: &RefCell<HashMap<String, WatchedIndicator>>,
    );
}

pub(crate) struct SeriesController<H: SeriesHost> {
    api: Api,
    host: H,
    pub(crate) action: gtk::Button,
    pub(crate) watched: gtk::Button,
    pub(crate) seasons_section: gtk::Box,
    seasons: adw::WrapBox,
    episodes_summary: gtk::Label,
    episodes_widget: gtk::Widget,
    pub(crate) status: gtk::Label,
    hide_empty_summary: bool,
    watched_handler: RefCell<Option<glib::SignalHandlerId>>,
    watched_state: RefCell<Option<Rc<Cell<bool>>>>,
    navigate: RefCell<Option<Navigate>>,
    play: RefCell<Option<Play>>,
    action_target: RefCell<Option<BaseItemDto>>,
    autoplay: Cell<bool>,
    loaded_once: Cell<bool>,
    season_request: Cell<u64>,
    next_target_request: Cell<u64>,
    prefetch_request: Cell<u64>,
    current_load: RefCell<Option<H::Load>>,
    series_abort: RefCell<Option<AbortHandle>>,
    season_abort: RefCell<Option<AbortHandle>>,
    next_target_abort: RefCell<Option<AbortHandle>>,
    prefetch_timer: RefCell<Option<glib::SourceId>>,
    prefetch_abort: RefCell<Option<AbortHandle>>,
    pending_bulk_snapshot: RefCell<Option<SeriesState>>,
    season_indicators: RefCell<HashMap<String, WatchedIndicator>>,
    episode_indicators: RefCell<HashMap<String, WatchedIndicator>>,
    state: RefCell<SeriesState>,
}

impl<H: SeriesHost> std::ops::Deref for SeriesController<H> {
    type Target = H;
    fn deref(&self) -> &H {
        &self.host
    }
}

impl<H: SeriesHost> Drop for SeriesController<H> {
    fn drop(&mut self) {
        self.cancel_prefetch();
        for slot in [
            &self.series_abort,
            &self.season_abort,
            &self.next_target_abort,
        ] {
            if let Some(h) = slot.borrow_mut().take() {
                h.abort();
            }
        }
    }
}

impl<H: SeriesHost> SeriesController<H> {
    pub fn new(api: Api, host: H, w: SeriesCommonWidgets) -> Rc<Self> {
        let ctrl = Rc::new(Self {
            api,
            host,
            action: w.action.clone(),
            watched: w.watched,
            seasons_section: w.seasons_section,
            seasons: w.seasons.clone(),
            episodes_summary: w.episodes_summary,
            episodes_widget: w.episodes_widget,
            status: w.status,
            hide_empty_summary: w.hide_empty_summary,
            watched_handler: RefCell::new(None),
            watched_state: RefCell::new(None),
            navigate: RefCell::new(None),
            play: RefCell::new(None),
            action_target: RefCell::new(None),
            autoplay: Cell::new(false),
            loaded_once: Cell::new(false),
            season_request: Cell::new(0),
            next_target_request: Cell::new(0),
            prefetch_request: Cell::new(0),
            current_load: RefCell::new(None),
            series_abort: RefCell::new(None),
            season_abort: RefCell::new(None),
            next_target_abort: RefCell::new(None),
            prefetch_timer: RefCell::new(None),
            prefetch_abort: RefCell::new(None),
            pending_bulk_snapshot: RefCell::new(None),
            season_indicators: RefCell::new(HashMap::new()),
            episode_indicators: RefCell::new(HashMap::new()),
            state: RefCell::new(SeriesState::default()),
        });
        let weak = Rc::downgrade(&ctrl);
        w.action.connect_clicked(move |_| {
            let Some(c) = weak.upgrade() else { return };
            let target = c.action_target.borrow().clone();
            let play = c.play.borrow().clone();
            if let (Some(episode), Some(play)) = (target, play) {
                play(episode);
            }
        });
        let weak_unmap = Rc::downgrade(&ctrl);
        w.seasons.connect_unmap(move |_| {
            if let Some(c) = weak_unmap.upgrade() {
                c.cancel_prefetch();
            }
        });
        ctrl
    }

    pub fn set_open_item(&self, cb: Navigate) {
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn set_play_item(&self, cb: Play) {
        *self.play.borrow_mut() = Some(cb);
    }

    pub fn load(self: &Rc<Self>, series_id: &str, name: &str) {
        self.load_internal(series_id, name, false);
    }

    pub fn load_and_play(self: &Rc<Self>, series_id: &str, name: &str) {
        self.autoplay.set(true);
        self.load_internal(series_id, name, false);
    }

    pub fn refresh(self: &Rc<Self>, series_id: &str, name: &str) {
        self.load_internal(series_id, name, true);
    }

    pub(crate) fn episode_seed(&self, episode_id: &str) -> Option<DetailSeed> {
        self.state.borrow().episode_seed(episode_id)
    }

    pub fn apply_user_data_updates(&self, updates: &[UserDataChangeItem]) -> bool {
        let (matched_ep, matched_series, active_items, target) = {
            let mut st = self.state.borrow_mut();
            let (ep, root) = st.apply_user_data_updates(updates);
            let active = st
                .active_season_id
                .as_ref()
                .and_then(|sid| st.loaded_seasons.get(sid))
                .cloned();
            let target = ep.then(|| st.action_target());
            (ep, root, active, target)
        };
        if matched_ep {
            self.sync_watched_indicators();
            if let Some(items) = active_items.as_deref() {
                self.update_episodes_summary(items);
            }
            if let Some(target) = target {
                self.apply_action_button(target.as_ref(), false);
            }
            return false;
        }
        matched_series
    }

    fn cancel_season_load(&self) {
        self.season_request
            .set(self.season_request.get().wrapping_add(1));
        if let Some(h) = self.season_abort.borrow_mut().take() {
            h.abort();
        }
    }

    fn cancel_next_target(&self) {
        self.next_target_request
            .set(self.next_target_request.get().wrapping_add(1));
        if let Some(h) = self.next_target_abort.borrow_mut().take() {
            h.abort();
        }
    }

    fn cancel_prefetch(&self) {
        self.prefetch_request
            .set(self.prefetch_request.get().wrapping_add(1));
        if let Some(source) = self.prefetch_timer.borrow_mut().take() {
            source.remove();
        }
        if let Some(h) = self.prefetch_abort.borrow_mut().take() {
            h.abort();
        }
    }

    fn load_internal(self: &Rc<Self>, series_id: &str, name: &str, preserve: bool) {
        let load = self.host.begin_load(&self.api, series_id);
        *self.current_load.borrow_mut() = Some(load.clone());
        if let Some(h) = self.series_abort.borrow_mut().take() {
            h.abort();
        }
        self.cancel_next_target();
        self.cancel_prefetch();
        self.cancel_season_load();
        let preferred_season_id = if preserve {
            let mut st = self.state.borrow_mut();
            st.series_id = series_id.to_string();
            st.active_season_id.clone()
        } else {
            *self.pending_bulk_snapshot.borrow_mut() = None;
            self.host.reset_header();
            self.clear_episode_widgets();
            self.episodes_widget.set_opacity(1.0);
            self.episodes_widget.set_sensitive(true);
            self.season_indicators.borrow_mut().clear();
            self.state.borrow_mut().reset(series_id);
            self.update_episodes_summary(&[]);
            self.status.set_text("Loading series…");
            self.status.set_visible(true);
            for child in crate::ui::children(&self.seasons) {
                self.seasons.remove(&child);
            }
            None
        };
        self.host.set_title(name);
        if !self.loaded_once.get() {
            self.action.set_visible(false);
            self.watched.set_visible(false);
        }

        let (api, id, (tx, rx)) = (self.api.clone(), series_id.to_string(), bounded(1));
        let (session, generation) = api.snapshot_with_generation();
        let id_task = id.clone();
        let join = runtime().spawn(async move {
            let _ = tx
                .send(
                    fetch_series_initial(
                        &api,
                        &session,
                        generation,
                        &id_task,
                        preferred_season_id.as_deref(),
                        !preserve,
                    )
                    .await,
                )
                .await;
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else { return };
            let Some(c) = weak.upgrade() else { return };
            if !c.host.is_current(&load, &c.api) {
                return;
            }
            c.loaded_once.set(true);
            match result {
                Ok(data) => c.apply_loaded_series(&id, data, preserve),
                Err(_) => {
                    c.autoplay.set(false);
                    let msg = "Could not load this series. Reopen the page to retry.";
                    let active_unloaded = {
                        let st = c.state.borrow();
                        st.active_season_id
                            .as_deref()
                            .is_some_and(|sid| !st.loaded_seasons.contains_key(sid))
                    };
                    if !c.episodes_widget.is_sensitive() || active_unloaded {
                        c.show_episode_error(msg);
                    } else {
                        c.status.set_text(msg);
                        c.status.set_visible(true);
                    }
                }
            }
        });
        *self.series_abort.borrow_mut() = Some(join.abort_handle());
    }

    fn apply_loaded_series(
        self: &Rc<Self>,
        series_id: &str,
        data: LoadedSeriesData,
        preserve: bool,
    ) {
        *self.pending_bulk_snapshot.borrow_mut() = None;
        let series = data.series.clone();
        let (active_sid, active_eps, season_count, progress, all_watched, target, season_ids) = {
            let mut st = self.state.borrow_mut();
            let (sid, eps) = st.apply_loaded(data);
            let ids: Vec<String> = st
                .seasons
                .iter()
                .filter_map(|s| s.id.clone().filter(|id| !id.is_empty()))
                .collect();
            (
                sid,
                eps,
                st.seasons.len(),
                st.progress(),
                st.all_watched(),
                st.action_target(),
                ids,
            )
        };
        self.host
            .apply_header(&self.api, &series, season_count, progress);
        self.sync_watched_indicators();
        self.configure_watched(&series);
        self.apply_action_button(target.as_ref(), true);
        if target.is_none() && !all_watched {
            self.resolve_next_action_target();
        }

        if preserve {
            let unchanged = {
                let ind = self.season_indicators.borrow();
                ind.len() == season_ids.len() && season_ids.iter().all(|id| ind.contains_key(id))
            };
            let (cur_sid, cur_ep_ids) = {
                let st = self.state.borrow();
                (st.active_season_id.clone(), st.active_episode_ids.clone())
            };
            if unchanged {
                if let Some(cur) = cur_sid {
                    if active_sid.as_deref() != Some(cur.as_str()) {
                        self.select_season(series_id, &cur);
                        return;
                    }
                    let new_ids: Vec<String> =
                        active_eps.iter().filter_map(|e| e.id.clone()).collect();
                    if !cur_ep_ids.is_empty() && cur_ep_ids == new_ids {
                        self.status.set_visible(false);
                        self.episodes_widget.set_opacity(1.0);
                        self.episodes_widget.set_sensitive(true);
                        self.update_episodes_summary(&active_eps);
                    } else {
                        self.render_episodes(active_eps);
                    }
                    self.schedule_adjacent_prefetch();
                    return;
                }
            }
            self.season_indicators.borrow_mut().clear();
            for child in crate::ui::children(&self.seasons) {
                self.seasons.remove(&child);
            }
        }

        self.state.borrow_mut().active_season_id = None;
        self.populate_season_pills(series_id, active_sid.as_deref());
    }

    fn populate_season_pills(self: &Rc<Self>, series_id: &str, initial_sid: Option<&str>) {
        let pills: Vec<(String, String, bool)> = {
            let st = self.state.borrow();
            st.seasons
                .iter()
                .filter_map(|s| {
                    let sid = s.id.clone().filter(|id| !id.is_empty())?;
                    Some((
                        sid,
                        s.name.clone().unwrap_or_else(|| "Season".into()),
                        st.season_watched(s),
                    ))
                })
                .collect()
        };
        self.seasons_section.set_visible(!pills.is_empty());
        let (mut first, mut selected) = (None::<gtk::ToggleButton>, None::<gtk::ToggleButton>);
        for (sid, label, watched) in pills {
            let btn = gtk::ToggleButton::with_label(&label);
            btn.add_css_class("season-pill");
            btn.set_cursor_from_name(Some("pointer"));
            if let Some(lbl) = btn.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
                lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                lbl.set_max_width_chars(24);
            }
            let frame = gtk::Overlay::new();
            frame.set_child(Some(&btn));
            self.season_indicators.borrow_mut().insert(
                sid.clone(),
                WatchedIndicator::add_to_season(&frame, watched),
            );
            if let Some(f) = &first {
                btn.set_group(Some(f));
            } else {
                first = Some(btn.clone());
            }
            if initial_sid == Some(sid.as_str()) {
                selected = Some(btn.clone());
            }
            let (weak, id) = (Rc::downgrade(self), series_id.to_string());
            btn.connect_toggled(move |b| {
                if b.is_active() {
                    if let Some(c) = weak.upgrade() {
                        c.select_season(&id, &sid);
                    }
                }
            });
            self.seasons.append(&frame);
        }
        if let Some(btn) = selected.or(first) {
            btn.set_active(true);
        } else {
            self.status.set_text("No seasons available.");
            self.status.set_visible(true);
            self.episodes_widget.set_visible(false);
        }
    }

    fn select_season(self: &Rc<Self>, series_id: &str, season_id: &str) {
        let Some(load) = self.current_load.borrow().clone() else {
            return;
        };
        if !self.host.is_current(&load, &self.api) {
            return;
        }
        let (already_active, in_memory, revision) = {
            let st = self.state.borrow();
            (
                st.active_season_id.as_deref() == Some(season_id),
                st.loaded_seasons.get(season_id).cloned(),
                st.revision,
            )
        };
        if already_active && in_memory.is_some() {
            return;
        }
        self.cancel_season_load();
        self.cancel_prefetch();
        let serial = self.season_request.get();
        self.state.borrow_mut().active_season_id = Some(season_id.to_string());

        if let Some(items) = in_memory {
            self.render_episodes(items);
            self.schedule_adjacent_prefetch();
            return;
        }
        let has_rendered = self.episodes_widget.is_visible()
            && !crate::ui::children(&self.episodes_widget).is_empty();
        if has_rendered {
            self.status.set_visible(false);
            self.episodes_widget.set_opacity(0.45);
            self.episodes_widget.set_sensitive(false);
            self.episodes_summary.set_text("Loading…");
            if self.hide_empty_summary {
                self.episodes_summary.set_visible(true);
            }
        } else {
            self.clear_episode_widgets();
            self.episodes_widget.set_opacity(1.0);
            self.episodes_widget.set_sensitive(true);
            self.episodes_widget.set_visible(false);
            self.update_episodes_summary(&[]);
            self.status.set_text("Loading episodes…");
            self.status.set_visible(true);
        }
        if self.pending_bulk_snapshot.borrow().is_some() {
            return;
        }

        let (api, id, sid, (tx, rx)) = (
            self.api.clone(),
            series_id.to_string(),
            season_id.to_string(),
            bounded(1),
        );
        let (session, generation) = api.snapshot_with_generation();
        let sid_task = sid.clone();
        let join = runtime().spawn(async move {
            let _ = tx
                .send(
                    fetch_season_episodes(
                        &api, &session, generation, &id, &sid_task, revision, true,
                    )
                    .await,
                )
                .await;
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(res) = rx.recv().await else { return };
            let Some(c) = weak.upgrade() else { return };
            if !c.host.is_current(&load, &c.api)
                || c.season_request.get() != serial
                || c.state.borrow().revision != revision
            {
                return;
            }
            match res {
                Ok(items) => {
                    let target = {
                        let mut st = c.state.borrow_mut();
                        st.loaded_seasons.insert(sid, items.clone());
                        c.action_target
                            .borrow()
                            .is_none()
                            .then(|| st.action_target())
                            .flatten()
                    };
                    c.sync_watched_indicators();
                    if target.is_some() {
                        c.apply_action_button(target.as_ref(), false);
                    }
                    c.render_episodes(items);
                    c.schedule_adjacent_prefetch();
                }
                Err(_) => {
                    c.show_episode_error(
                        "Could not load episodes. Select another season and try again.",
                    );
                }
            }
        });
        *self.season_abort.borrow_mut() = Some(join.abort_handle());
    }

    fn show_episode_error(&self, message: &str) {
        self.state.borrow_mut().active_season_id = None;
        self.clear_episode_widgets();
        self.episodes_widget.set_opacity(1.0);
        self.episodes_widget.set_sensitive(true);
        self.episodes_widget.set_visible(false);
        self.update_episodes_summary(&[]);
        self.status.set_text(message);
        self.status.set_visible(true);
    }

    fn schedule_adjacent_prefetch(self: &Rc<Self>) {
        self.cancel_prefetch();
        if self.pending_bulk_snapshot.borrow().is_some() {
            return;
        }
        let Some(load) = self.current_load.borrow().clone() else {
            return;
        };
        if !self.host.is_current(&load, &self.api) {
            return;
        }
        let (series_id, revision, targets) = {
            let st = self.state.borrow();
            (st.series_id.clone(), st.revision, st.adjacent_season_ids())
        };
        if series_id.is_empty() || targets.is_empty() {
            return;
        }
        let serial = self.prefetch_request.get();
        let weak = Rc::downgrade(self);
        let source =
            glib::timeout_add_local_once(std::time::Duration::from_millis(150), move || {
                let Some(c) = weak.upgrade() else { return };
                *c.prefetch_timer.borrow_mut() = None;
                if !c.seasons.is_mapped()
                    || !c.host.is_current(&load, &c.api)
                    || c.prefetch_request.get() != serial
                    || c.pending_bulk_snapshot.borrow().is_some()
                    || c.state.borrow().revision != revision
                {
                    return;
                }
                let (api, (tx, rx)) = (c.api.clone(), bounded(targets.len()));
                let (session, generation) = api.snapshot_with_generation();
                let join = runtime().spawn(async move {
                    for sid in targets {
                        if api.generation() != generation {
                            break;
                        }
                        if let Ok(eps) = fetch_season_episodes(
                            &api, &session, generation, &series_id, &sid, revision, true,
                        )
                        .await
                        {
                            if tx.send((sid, eps)).await.is_err() {
                                break;
                            }
                        }
                    }
                });
                *c.prefetch_abort.borrow_mut() = Some(join.abort_handle());
                let weak_rx = Rc::downgrade(&c);
                glib::spawn_future_local(async move {
                    while let Ok((sid, items)) = rx.recv().await {
                        let Some(c) = weak_rx.upgrade() else { return };
                        if !c.host.is_current(&load, &c.api)
                            || c.prefetch_request.get() != serial
                            || c.pending_bulk_snapshot.borrow().is_some()
                            || c.state.borrow().revision != revision
                        {
                            return;
                        }
                        let watched = {
                            let mut st = c.state.borrow_mut();
                            st.loaded_seasons.entry(sid.clone()).or_insert(items);
                            st.seasons
                                .iter()
                                .find(|s| s.id.as_deref() == Some(sid.as_str()))
                                .map(|s| st.season_watched(s))
                        };
                        if let Some(watched) = watched {
                            if let Some(m) = c.season_indicators.borrow().get(&sid) {
                                m.set_watched(watched);
                            }
                        }
                    }
                });
            });
        *self.prefetch_timer.borrow_mut() = Some(source);
    }

    fn resolve_next_action_target(self: &Rc<Self>) {
        let Some(load) = self.current_load.borrow().clone() else {
            return;
        };
        if !self.host.is_current(&load, &self.api) {
            return;
        }
        self.cancel_next_target();
        let serial = self.next_target_request.get();
        let (series_id, revision, fallback_sid, watched_ids) = {
            let st = self.state.borrow();
            let watched: HashSet<String> = st
                .loaded_seasons
                .values()
                .flatten()
                .filter(|e| fully_watched(e))
                .filter_map(|e| e.id.clone())
                .collect();
            (
                st.series_id.clone(),
                st.revision,
                st.first_unloaded_unplayed_season_id(),
                watched,
            )
        };
        if series_id.is_empty() {
            return;
        }
        let (api, (tx, rx)) = (self.api.clone(), bounded(1));
        let (session, generation) = api.snapshot_with_generation();
        let join = runtime().spawn(async move {
            let next_up = api
                .next_up_for_series_with(&session, generation, &series_id, 1)
                .await
                .ok()
                .and_then(|items| {
                    items
                        .into_iter()
                        .find(|ep| ep.series_id.as_deref().is_none_or(|id| id == series_id))
                })
                .filter(|e| {
                    !fully_watched(e) && !e.id.as_deref().is_some_and(|id| watched_ids.contains(id))
                });
            let resolved = if let Some(ep) = next_up {
                Some((ep, None))
            } else if let Some(sid) = fallback_sid {
                fetch_season_episodes(&api, &session, generation, &series_id, &sid, revision, true)
                    .await
                    .ok()
                    .and_then(|eps| {
                        eps.iter()
                            .find(|e| !fully_watched(e))
                            .cloned()
                            .map(|ep| (ep, Some((sid, eps))))
                    })
            } else {
                None
            };
            let _ = tx.send(resolved).await;
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(Some((ep, fetched_season))) = rx.recv().await else {
                return;
            };
            let Some(c) = weak.upgrade() else { return };
            if !c.host.is_current(&load, &c.api)
                || c.next_target_request.get() != serial
                || c.state.borrow().revision != revision
            {
                return;
            }
            let target = {
                let mut st = c.state.borrow_mut();
                st.next_up = Some(ep);
                if let Some((sid, eps)) = fetched_season {
                    st.loaded_seasons.entry(sid).or_insert(eps);
                }
                st.persist_cache(&c.api, &[]);
                st.action_target()
            };
            c.apply_action_button(target.as_ref(), false);
        });
        *self.next_target_abort.borrow_mut() = Some(join.abort_handle());
    }

    fn clear_episode_widgets(&self) {
        self.state.borrow_mut().active_episode_ids.clear();
        self.episode_indicators.borrow_mut().clear();
        self.host.clear_episodes();
    }

    fn render_episodes(self: &Rc<Self>, mut items: Vec<BaseItemDto>) {
        items.sort_by_key(|ep| ep.index_number.unwrap_or(0));
        self.clear_episode_widgets();
        self.episodes_widget.set_opacity(1.0);
        self.episodes_widget.set_sensitive(true);
        self.status.set_text("No episodes available.");
        self.status.set_visible(items.is_empty());
        self.episodes_widget.set_visible(!items.is_empty());
        self.state.borrow_mut().active_episode_ids =
            items.iter().filter_map(|ep| ep.id.clone()).collect();
        self.update_episodes_summary(&items);
        let weak = Rc::downgrade(self);
        let on_watch: Rc<dyn Fn(String, bool)> = Rc::new(move |id, watched| {
            if let Some(c) = weak.upgrade() {
                c.handle_watch_update(Some(&id), watched);
            }
        });
        self.host.render_episodes(
            &self.api,
            items,
            self.navigate.borrow().clone(),
            on_watch,
            &self.episode_indicators,
        );
    }

    fn configure_watched(self: &Rc<Self>, series: &BaseItemDto) {
        if let Some(handler) = self.watched_handler.borrow_mut().take() {
            self.watched.disconnect(handler);
        }
        let weak: Weak<Self> = Rc::downgrade(self);
        let weak_done = weak.clone();
        let on_change: Rc<dyn Fn(bool)> = Rc::new(move |watched| {
            if let Some(c) = weak.upgrade() {
                c.handle_watch_update(None, watched);
            }
        });
        let on_finish: Rc<dyn Fn(bool)> = Rc::new(move |ok| {
            if let Some(c) = weak_done.upgrade() {
                c.handle_bulk_watch_finish(ok);
            }
        });
        let (state, handler) = configure_watched_button(
            &self.watched,
            &self.api,
            series,
            H::WATCHED_ACTIVE_CLASS,
            Some(on_change),
            Some(on_finish),
        );
        *self.watched_state.borrow_mut() = Some(state);
        *self.watched_handler.borrow_mut() = handler;
    }

    fn sync_ui_after_watch(self: &Rc<Self>, sync_series_button: bool) {
        let (series_dto, season_count, progress, all_watched, target, active_loaded, active_eps) = {
            let st = self.state.borrow();
            let active_loaded = st
                .active_season_id
                .as_deref()
                .is_none_or(|id| st.loaded_seasons.contains_key(id));
            (
                st.series.clone(),
                st.seasons.len(),
                st.progress(),
                st.all_watched(),
                st.action_target(),
                active_loaded,
                st.active_episodes().to_vec(),
            )
        };
        if let Some(series) = series_dto.as_ref() {
            self.host.update_progress(series, season_count, progress);
        }
        if active_loaded {
            self.update_episodes_summary(&active_eps);
        }
        self.sync_watched_indicators();
        if sync_series_button {
            if let Some(state) = self.watched_state.borrow().as_ref() {
                state.set(all_watched);
            }
            set_watched_icon(&self.watched, all_watched, H::WATCHED_ACTIVE_CLASS);
        }
        self.apply_action_button(target.as_ref(), false);
        if target.is_none() && !all_watched {
            self.resolve_next_action_target();
        }
    }

    fn handle_watch_update(self: &Rc<Self>, episode_id: Option<&str>, watched: bool) {
        self.cancel_next_target();
        if episode_id.is_none() {
            *self.pending_bulk_snapshot.borrow_mut() = Some(self.state.borrow().clone());
            self.cancel_season_load();
            self.cancel_prefetch();
        }
        {
            let mut st = self.state.borrow_mut();
            let modified: Vec<String> = match episode_id {
                Some(id) => st.toggle_episode_watched(id, watched).into_iter().collect(),
                None => {
                    st.toggle_series_watched(watched);
                    st.loaded_seasons.keys().cloned().collect()
                }
            };
            st.persist_cache(&self.api, &modified);
        }
        self.sync_ui_after_watch(episode_id.is_some());
    }

    fn handle_bulk_watch_finish(self: &Rc<Self>, succeeded: bool) {
        let snapshot = self.pending_bulk_snapshot.borrow_mut().take();
        let Some(load) = self.current_load.borrow().clone() else {
            return;
        };
        if !self.host.is_current(&load, &self.api) {
            return;
        }
        if !succeeded {
            if let Some(snapshot) = snapshot {
                if snapshot.series_id != self.state.borrow().series_id {
                    return;
                }
                self.cancel_season_load();
                self.cancel_next_target();
                self.cancel_prefetch();
                {
                    let mut st = self.state.borrow_mut();
                    let restored = st.restore_from_snapshot(snapshot);
                    st.persist_cache(&self.api, &restored);
                }
                self.sync_ui_after_watch(true);
            }
        }
        let pending = {
            let st = self.state.borrow();
            st.active_season_id
                .as_ref()
                .filter(|sid| !st.loaded_seasons.contains_key(sid.as_str()))
                .map(|sid| (st.series_id.clone(), sid.clone()))
        };
        if let Some((series_id, sid)) = pending {
            self.select_season(&series_id, &sid);
        }
    }

    fn sync_watched_indicators(&self) {
        let (seasons, episodes) = (
            self.season_indicators.borrow().clone(),
            self.episode_indicators.borrow().clone(),
        );
        let st = self.state.borrow();
        for s in &st.seasons {
            if let Some(m) = s.id.as_deref().and_then(|id| seasons.get(id)) {
                m.set_watched(st.season_watched(s));
            }
        }
        for ep in st.active_episodes() {
            if let Some(m) = ep.id.as_deref().and_then(|id| episodes.get(id)) {
                m.set_watched(fully_watched(ep));
            }
        }
    }

    fn apply_action_button(&self, target: Option<&(BaseItemDto, bool)>, allow_autoplay: bool) {
        let Some((ep, rewatch)) = target else {
            self.action.set_visible(false);
            *self.action_target.borrow_mut() = None;
            if allow_autoplay {
                self.autoplay.set(false);
            }
            return;
        };
        let has_progress = ep
            .user_data
            .as_ref()
            .and_then(|d| d.playback_position_ticks)
            .is_some_and(|t| t > 0 && !fully_watched(ep));
        let label = if *rewatch {
            "Rewatch".to_string()
        } else if has_progress {
            format!("Resume: {}", card::episode_label(ep))
        } else {
            format!("Next up: {}", card::episode_label(ep))
        };
        set_play_button_content(&self.action, &label);
        self.action.set_visible(true);
        *self.action_target.borrow_mut() = Some(ep.clone());
        if allow_autoplay && self.autoplay.replace(false) {
            if let Some(play) = self.play.borrow().clone() {
                play(ep.clone());
            }
        }
    }

    fn update_episodes_summary(&self, items: &[BaseItemDto]) {
        if items.is_empty() {
            self.episodes_summary.set_text("");
            if self.hide_empty_summary {
                self.episodes_summary.set_visible(false);
            }
            return;
        }
        let watched = items.iter().filter(|e| fully_watched(e)).count();
        let total = items.len();
        self.episodes_summary.set_text(&format!(
            "{total} {}  ·  {watched} watched",
            if total == 1 { "episode" } else { "episodes" }
        ));
        if self.hide_empty_summary {
            self.episodes_summary.set_visible(true);
        }
    }
}

fn next_cache_revision() -> u64 {
    static NEXT: OnceLock<AtomicU64> = OnceLock::new();
    NEXT.get_or_init(|| {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        AtomicU64::new(seed.max(1))
    })
    .fetch_add(1, Ordering::Relaxed)
}

fn season_has_unplayed(season: &BaseItemDto) -> bool {
    !fully_watched(season)
        && season
            .user_data
            .as_ref()
            .and_then(|d| d.unplayed_item_count)
            .is_none_or(|c| c > 0)
}

pub(crate) fn resolve_initial_season_id(
    seasons: &[BaseItemDto],
    next_up: Option<&BaseItemDto>,
) -> Option<String> {
    if let Some(next) = next_up {
        let target = next
            .season_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| next.parent_id.as_deref().filter(|s| !s.is_empty()));
        if let Some(id) = target.filter(|id| seasons.iter().any(|s| s.id.as_deref() == Some(*id))) {
            return Some(id.to_string());
        }
        if let Some(idx) = next.parent_index_number {
            if let Some(id) = seasons
                .iter()
                .find(|s| s.index_number == Some(idx))
                .and_then(|s| s.id.as_deref())
                .filter(|s| !s.is_empty())
            {
                return Some(id.to_string());
            }
        }
    }
    let find = |pred: fn(&BaseItemDto) -> bool| {
        seasons
            .iter()
            .find(|s| s.id.as_deref().is_some_and(|id| !id.is_empty()) && pred(s))
            .and_then(|s| s.id.clone())
    };
    find(|s| season_has_unplayed(s) && s.index_number != Some(0))
        .or_else(|| find(season_has_unplayed))
        .or_else(|| find(|s| s.index_number != Some(0)))
        .or_else(|| find(|_| true))
}

async fn save_series_meta_cache(scope: &CacheScope, series_id: &str, meta: SeriesMetadataCache) {
    let sc = scope.clone();
    let seasons_key = format!("seasons:{series_id}");
    let next_key = format!("next_up:{series_id}");
    let next_items: Vec<BaseItemDto> = meta.next_up.into_iter().collect();
    let _ = cache::with_store(move |s| {
        s.upsert_items(&sc, &[meta.series], true)?;
        s.save_bundle(
            &sc,
            &[],
            &[(&seasons_key, &meta.seasons), (&next_key, &next_items)],
        )
    })
    .await;
}

async fn read_series_meta_cache(
    scope: &CacheScope,
    series_id: &str,
) -> Option<SeriesMetadataCache> {
    let sc = scope.clone();
    let sid = series_id.to_string();
    let seasons_key = format!("seasons:{series_id}");
    let next_key = format!("next_up:{series_id}");
    cache::with_store(move |s| {
        let Some(series) = s.get_item(&sc, &sid)? else {
            return Ok(None);
        };
        if !series.is_detail {
            return Ok(None);
        }
        let Some(seasons) = s.get_collection(&sc, &seasons_key)? else {
            return Ok(None);
        };
        let next_up = s
            .get_collection(&sc, &next_key)?
            .and_then(|c| c.items.into_iter().next());
        Ok(Some(SeriesMetadataCache {
            series: series.item,
            seasons: seasons.items,
            next_up,
            revision: seasons.updated_at_ms.max(1) as u64,
        }))
    })
    .await
    .flatten()
}

async fn save_season_episodes_cache(
    scope: &CacheScope,
    season_id: &str,
    episodes: Vec<BaseItemDto>,
) {
    let sc = scope.clone();
    let key = format!("episodes:{season_id}");
    let _ = cache::with_store(move |s| s.save_bundle(&sc, &[], &[(&key, &episodes)])).await;
}

async fn read_season_episodes_cache(
    scope: &CacheScope,
    season_id: &str,
) -> Option<Vec<BaseItemDto>> {
    let sc = scope.clone();
    let key = format!("episodes:{season_id}");
    cache::with_store(move |s| s.get_collection(&sc, &key))
        .await
        .flatten()
        .map(|c| c.items)
}

async fn fetch_and_cache_metadata(
    api: &Api,
    session: &Session,
    generation: u64,
    scope: Option<&CacheScope>,
    series_id: &str,
) -> anyhow::Result<SeriesMetadataCache> {
    let (series, seasons, next_up_items) = tokio::try_join!(
        api.item_with(session, generation, series_id, crate::api::FIELD_DETAIL),
        api.seasons_with(session, generation, series_id),
        api.next_up_for_series_with(session, generation, series_id, 1),
    )?;
    let next_up = next_up_items
        .into_iter()
        .find(|ep| ep.series_id.as_deref().is_none_or(|id| id == series_id));
    let fresh = SeriesMetadataCache {
        series,
        seasons,
        next_up,
        revision: next_cache_revision(),
    };
    if api.generation() == generation {
        if let Some(scope) = scope {
            save_series_meta_cache(scope, series_id, fresh.clone()).await;
        }
    }
    Ok(fresh)
}

pub(crate) async fn fetch_series_initial(
    api: &Api,
    session: &Session,
    generation: u64,
    series_id: &str,
    preferred_season_id: Option<&str>,
    use_cache: bool,
) -> anyhow::Result<LoadedSeriesData> {
    let scope = CacheScope::from_session(session);
    let cached = match (use_cache, scope.as_ref()) {
        (true, Some(scope)) => read_series_meta_cache(scope, series_id).await,
        _ => None,
    };
    let meta = match cached {
        Some(cached) => cached,
        None => {
            fetch_and_cache_metadata(api, session, generation, scope.as_ref(), series_id).await?
        }
    };
    let active_season_id = preferred_season_id
        .filter(|id| meta.seasons.iter().any(|s| s.id.as_deref() == Some(*id)))
        .map(str::to_string)
        .or_else(|| resolve_initial_season_id(&meta.seasons, meta.next_up.as_ref()));
    let active_episodes = match active_season_id.as_deref() {
        Some(sid) => {
            fetch_season_episodes(
                api,
                session,
                generation,
                series_id,
                sid,
                meta.revision,
                use_cache,
            )
            .await?
        }
        None => Vec::new(),
    };
    Ok(LoadedSeriesData {
        series: meta.series,
        seasons: meta.seasons,
        next_up: meta.next_up,
        active_season_id,
        active_episodes,
        revision: meta.revision,
    })
}

pub(crate) async fn fetch_season_episodes(
    api: &Api,
    session: &Session,
    generation: u64,
    series_id: &str,
    season_id: &str,
    _expected_revision: u64,
    use_cache: bool,
) -> anyhow::Result<Vec<BaseItemDto>> {
    let scope = CacheScope::from_session(session);
    if use_cache {
        if let Some(scope) = scope.as_ref() {
            if let Some(episodes) = read_season_episodes_cache(scope, season_id).await {
                return Ok(episodes);
            }
        }
    }
    let mut episodes = api
        .episodes_with(session, generation, series_id, Some(season_id))
        .await?;
    episodes.sort_by_key(|e| e.index_number.unwrap_or(0));
    if api.generation() == generation {
        if let Some(scope) = scope.as_ref() {
            save_season_episodes_cache(scope, season_id, episodes.clone()).await;
        }
    }
    Ok(episodes)
}

enum SeriesViewInner {
    Clean(crate::ui::clean::series::SeriesView),
    Editorial(crate::ui::editorial::series::SeriesView),
}

pub struct SeriesView {
    pub widget: gtk::Box,
    inner: SeriesViewInner,
}

impl SeriesView {
    pub fn new(api: Api, editorial: bool) -> Self {
        if editorial {
            let view = crate::ui::editorial::series::SeriesView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: SeriesViewInner::Editorial(view),
            }
        } else {
            let view = crate::ui::clean::series::SeriesView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: SeriesViewInner::Clean(view),
            }
        }
    }

    pub fn palette_page(&self) -> Option<&MediaPage> {
        match &self.inner {
            SeriesViewInner::Clean(_) => None,
            SeriesViewInner::Editorial(view) => Some(view.page()),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        match &self.inner {
            SeriesViewInner::Clean(view) => view.set_open_item(cb),
            SeriesViewInner::Editorial(view) => view.set_open_item(cb),
        }
    }

    pub fn set_play_item(&self, cb: Play) {
        match &self.inner {
            SeriesViewInner::Clean(view) => view.set_play_item(cb),
            SeriesViewInner::Editorial(view) => view.set_play_item(cb),
        }
    }

    pub fn load(&self, series_id: &str, name: &str) {
        match &self.inner {
            SeriesViewInner::Clean(view) => view.load(series_id, name),
            SeriesViewInner::Editorial(view) => view.load(series_id, name),
        }
    }

    pub fn load_and_play(&self, series_id: &str, name: &str) {
        match &self.inner {
            SeriesViewInner::Clean(view) => view.load_and_play(series_id, name),
            SeriesViewInner::Editorial(view) => view.load_and_play(series_id, name),
        }
    }

    pub fn refresh(&self, series_id: &str, name: &str) {
        match &self.inner {
            SeriesViewInner::Clean(view) => view.refresh(series_id, name),
            SeriesViewInner::Editorial(view) => view.refresh(series_id, name),
        }
    }

    pub(crate) fn episode_seed(&self, episode_id: &str) -> Option<DetailSeed> {
        match &self.inner {
            SeriesViewInner::Clean(view) => view.episode_seed(episode_id),
            SeriesViewInner::Editorial(view) => view.episode_seed(episode_id),
        }
    }

    pub fn apply_user_data_updates(&self, updates: &[UserDataChangeItem]) -> bool {
        match &self.inner {
            SeriesViewInner::Clean(view) => view.apply_user_data_updates(updates),
            SeriesViewInner::Editorial(view) => view.apply_user_data_updates(updates),
        }
    }
}

#[cfg(test)]
mod lazy_series_tests {
    use super::*;
    use crate::api::Client;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct MockSeriesServer {
        base: String,
        reqs: Arc<Mutex<Vec<String>>>,
        ep_bytes: Arc<Mutex<usize>>,
        eager_bytes: usize,
        handle: tokio::task::JoinHandle<()>,
    }

    fn season(i: i64, count: i64, played: bool, unplayed: i64) -> BaseItemDto {
        serde_json::from_value(json!({
            "Id": format!("season-{i}"), "Name": format!("Season {i}"), "Type": "Season",
            "IndexNumber": i, "ChildCount": count,
            "UserData": {"Played": played, "UnplayedItemCount": unplayed}
        }))
        .unwrap()
    }

    fn episode(series_id: &str, s: i64, e: i64, played: bool) -> BaseItemDto {
        serde_json::from_value(json!({
            "Id": format!("s{s}-e{e:02}"), "Name": format!("Episode {e}"), "Type": "Episode",
            "SeriesId": series_id, "SeasonId": format!("season-{s}"), "ParentId": format!("season-{s}"),
            "ParentIndexNumber": s, "IndexNumber": e, "Overview": format!("Synopsis for S{s}E{e:02}."),
            "UserData": {"Played": played}
        }))
        .unwrap()
    }

    struct SeasonGate {
        season_id: &'static str,
        armed: std::sync::atomic::AtomicBool,
        notify: tokio::sync::Notify,
    }

    fn spawn_series_server(
        series_id: &'static str,
        season_count: i64,
        eps_per_season: i64,
        next_season: i64,
        gate: Option<Arc<SeasonGate>>,
    ) -> MockSeriesServer {
        let total = season_count * eps_per_season;
        let unplayed = (season_count - next_season + 1) * eps_per_season;
        let series_json = Arc::new(json!({"Id": series_id, "Name": "Show", "Type": "Series", "RecursiveItemCount": total, "UserData": {"Played": false, "UnplayedItemCount": unplayed}}).to_string());
        let seasons_json = Arc::new(json!({"Items": (1..=season_count).map(|s| season(s, eps_per_season, s < next_season, if s < next_season { 0 } else { eps_per_season })).collect::<Vec<_>>()}).to_string());
        let next_up_json =
            Arc::new(json!({"Items": [episode(series_id, next_season, 1, false)]}).to_string());
        let (mut per_season, mut all) = (HashMap::new(), Vec::with_capacity(total as usize));
        for s in 1..=season_count {
            let eps: Vec<_> = (1..=eps_per_season)
                .map(|e| episode(series_id, s, e, s < next_season))
                .collect();
            per_season.insert(format!("season-{s}"), json!({"Items": eps}).to_string());
            all.extend(eps);
        }
        let per_season = Arc::new(per_season);
        let eager_bytes = json!({"Items": all}).to_string().len();
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let ep_bytes = Arc::new(Mutex::new(0usize));
        let (reqs_s, bytes_s) = (reqs.clone(), ep_bytes.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = runtime().spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(format!("http://{}", listener.local_addr().unwrap()))
                .unwrap();
            while let Ok((mut sock, _)) = listener.accept().await {
                let (series_json, seasons_json, next_up_json, per_season, reqs_s, bytes_s, gate) = (
                    series_json.clone(),
                    seasons_json.clone(),
                    next_up_json.clone(),
                    per_season.clone(),
                    reqs_s.clone(),
                    bytes_s.clone(),
                    gate.clone(),
                );
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        if let Ok(b) = sock.read_u8().await {
                            buf.push(b);
                        } else {
                            return;
                        }
                    }
                    let line = String::from_utf8_lossy(&buf);
                    let target = line.split_whitespace().nth(1).unwrap().to_string();
                    reqs_s.lock().unwrap().push(target.clone());
                    let url = reqwest::Url::parse(&format!("http://t{target}")).unwrap();
                    let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
                    let body = match url.path() {
                        p if p.ends_with(&format!("/Items/{series_id}")) => {
                            (*series_json).clone()
                        }
                        p if p == format!("/Shows/{series_id}/Seasons") => {
                            assert_eq!(
                                q.get("fields").map(String::as_str),
                                Some(crate::api::FIELD_SEASON)
                            );
                            (*seasons_json).clone()
                        }
                        "/Shows/NextUp" => {
                            assert_eq!(q.get("SeriesId").map(String::as_str), Some(series_id));
                            assert_eq!(q.get("Limit").map(String::as_str), Some("1"));
                            (*next_up_json).clone()
                        }
                        p if p == format!("/Shows/{series_id}/Episodes") => {
                            let sid = q.get("seasonId").expect("missing seasonId");
                            if let Some(g) = gate.as_ref().filter(|g| {
                                g.season_id == sid && g.armed.swap(false, Ordering::AcqRel)
                            }) {
                                g.notify.notified().await;
                            }
                            let p = per_season[sid].clone();
                            *bytes_s.lock().unwrap() += p.len();
                            p
                        }
                        _ => r#"{"Items":[]}"#.into(),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        MockSeriesServer {
            base: rx.recv().unwrap(),
            reqs,
            ep_bytes,
            eager_bytes,
            handle,
        }
    }

    #[test]
    fn lazy_series_state_and_twenty_season_fetch_cache_contract() {
        let seasons = [
            season(0, 4, false, 4),
            season(1, 24, true, 0),
            season(2, 24, false, 24),
        ];
        let ep_s2 = episode("s", 2, 5, false);
        assert_eq!(
            resolve_initial_season_id(&seasons, Some(&ep_s2)).as_deref(),
            Some("season-2")
        );
        assert_eq!(
            resolve_initial_season_id(&seasons, None).as_deref(),
            Some("season-2")
        );
        assert_eq!(
            resolve_initial_season_id(&[season(0, 4, true, 0), season(1, 24, true, 0)], None)
                .as_deref(),
            Some("season-1")
        );

        let mut st = SeriesState {
            series: Some(serde_json::from_value(json!({"Id":"s","Type":"Series","RecursiveItemCount":480,"UserData":{"Played":false,"UnplayedItemCount":120}})).unwrap()),
            seasons: (1..=20).map(|s| season(s, 24, s <= 15, if s <= 15 { 0 } else { 24 })).collect(),
            active_season_id: Some("season-16".into()),
            next_up: Some(episode("s", 16, 1, false)),
            loaded_seasons: HashMap::from([("season-16".into(), (1..=24).map(|e| episode("s", 16, e, false)).collect())]),
            ..Default::default()
        };
        assert_eq!(
            st.progress(),
            Some(SeriesProgress {
                watched: 360,
                total: 480
            })
        );
        assert!(st.season_watched(&st.seasons[0]) && !st.season_watched(&st.seasons[15]));
        assert_eq!(
            st.toggle_episode_watched("s16-e01", true).as_deref(),
            Some("season-16")
        );
        assert_eq!(
            st.progress(),
            Some(SeriesProgress {
                watched: 361,
                total: 480
            })
        );
        assert_eq!(st.action_target().unwrap().0.id.as_deref(), Some("s16-e02"));
        // S2: exhausting the only loaded season must not fall back to an already-watched episode.
        for e in 2..=24 {
            st.toggle_episode_watched(&format!("s16-e{e:02}"), true);
        }
        assert!(st.action_target().is_none() && !st.all_watched());
        assert_eq!(
            st.first_unloaded_unplayed_season_id().as_deref(),
            Some("season-17")
        );
        // N1: if resolver advanced next_up to season-17 before s16-e24 rolled back, restore s16-e24.
        st.next_up = Some(episode("s", 17, 1, false));
        st.toggle_episode_watched("s16-e24", false);
        assert_eq!(st.action_target().unwrap().0.id.as_deref(), Some("s16-e24"));
        st.toggle_episode_watched("s16-e24", true);
        // S4: snapshot restore recovers partial watched state and resume ticks instead of inverting all.
        st.toggle_episode_watched("s16-e02", false);
        st.loaded_seasons.get_mut("season-16").unwrap()[1]
            .user_data
            .as_mut()
            .unwrap()
            .playback_position_ticks = Some(42_000_000);
        let snap = st.clone();
        st.toggle_series_watched(true);
        assert!(st.all_watched() && st.action_target().unwrap().1);
        st.restore_from_snapshot(snap);
        assert_eq!(
            st.progress(),
            Some(SeriesProgress {
                watched: 383,
                total: 480
            })
        );
        assert_eq!(
            st.loaded_seasons["season-16"][1]
                .user_data
                .as_ref()
                .and_then(|d| d.playback_position_ticks),
            Some(42_000_000)
        );
        st.toggle_series_watched(true);
        assert!(st.all_watched() && st.action_target().unwrap().1);

        let _guard = crate::ui::cache::CACHE_ENV_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!(
            "plenka-lazy-series-{}-{}",
            std::process::id(),
            next_cache_revision()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let prev = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", &root);

        let res = std::panic::catch_unwind(|| {
            let srv = spawn_series_server("series-20", 20, 24, 14, None);
            runtime().block_on(async {
                let (api, _) = Api::new(Client::new(&srv.base, "dev".into()));
                let mut sa = api.snapshot();
                (sa.user_id, sa.token) = (Some("user-a".into()), Some("tok-a".into()));
                api.set_session(sa.clone());
                let ga = api.generation();

                let init = fetch_series_initial(&api, &sa, ga, "series-20", None, true)
                    .await
                    .unwrap();
                assert_eq!(init.active_season_id.as_deref(), Some("season-14"));
                assert_eq!(
                    (init.active_episodes.len(), srv.reqs.lock().unwrap().len()),
                    (24, 4)
                );
                assert!(srv.eager_bytes / *srv.ep_bytes.lock().unwrap() >= 18);

                let s3 = fetch_season_episodes(
                    &api,
                    &sa,
                    ga,
                    "series-20",
                    "season-3",
                    init.revision,
                    true,
                )
                .await
                .unwrap();
                assert_eq!((s3.len(), srv.reqs.lock().unwrap().len()), (24, 5));
                let hit = fetch_series_initial(&api, &sa, ga, "series-20", None, true)
                    .await
                    .unwrap();
                let s3_hit = fetch_season_episodes(
                    &api,
                    &sa,
                    ga,
                    "series-20",
                    "season-3",
                    hit.revision,
                    true,
                )
                .await
                .unwrap();
                assert_eq!((s3_hit.len(), srv.reqs.lock().unwrap().len()), (24, 5));

                let mut sb = sa.clone();
                sb.user_id = Some("user-b".into());
                api.set_session(sb.clone());
                let before = srv.reqs.lock().unwrap().len();
                let sb_init =
                    fetch_series_initial(&api, &sb, api.generation(), "series-20", None, true)
                        .await
                        .unwrap();
                assert_eq!(sb_init.active_episodes.len(), 24);
                assert_eq!(srv.reqs.lock().unwrap().len() - before, 4);
            });
            srv.handle.abort();
        });
        match prev {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
        if let Err(payload) = res {
            std::panic::resume_unwind(payload);
        }
    }

    fn by_class(root: &gtk::Widget, class: &str, out: &mut Vec<gtk::Widget>) {
        if root.has_css_class(class) {
            out.push(root.clone());
        }
        let mut cur = root.first_child();
        while let Some(w) = cur {
            by_class(&w, class, out);
            cur = w.next_sibling();
        }
    }

    fn assert_gtk_lazy_series(editorial: bool) {
        adw::init().unwrap();
        let cache_root = std::env::temp_dir().join(format!(
            "plenka-gtk-series-{editorial}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cache_root);
        std::fs::create_dir_all(&cache_root).unwrap();
        std::env::set_var("XDG_CACHE_HOME", &cache_root);

        let gate = Arc::new(SeasonGate {
            season_id: "season-5",
            armed: std::sync::atomic::AtomicBool::new(true),
            notify: tokio::sync::Notify::new(),
        });
        let srv = spawn_series_server("show-lazy", 5, 2, 2, Some(gate.clone()));
        let (api, _) = Api::new(Client::new(&srv.base, "test".into()));
        let mut s = api.snapshot();
        (s.user_id, s.token) = (
            Some(format!("gtk-{editorial}-{}", std::process::id())),
            Some("tok".into()),
        );
        api.set_session(s);

        let view = SeriesView::new(api, editorial);
        let win = gtk::Window::builder()
            .default_width(1100)
            .default_height(800)
            .child(&view.widget)
            .build();
        win.present();
        view.load("show-lazy", "Show");

        let root: gtk::Widget = view.widget.clone().upcast();
        let pump = || {
            let ctx = glib::MainContext::default();
            while ctx.pending() {
                ctx.iteration(false);
            }
        };
        let wait = |cond: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < end {
                pump();
                if cond() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let ep_reqs = || {
            srv.reqs
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.contains("/Episodes"))
                .cloned()
                .collect::<Vec<_>>()
        };
        wait(&|| {
            let mut l = Vec::new();
            by_class(&root, "episode-list", &mut l);
            l.first().is_some_and(|w| crate::ui::children(w).len() == 2)
        });
        // Initial paint loads only the active season (no competing prefetch).
        assert!(ep_reqs().len() == 1 && ep_reqs()[0].contains("seasonId=season-2"));

        let (mut badges, mut pills, mut lists) = (Vec::new(), Vec::new(), Vec::new());
        by_class(&root, "season-watched-indicator", &mut badges);
        by_class(&root, "season-pill", &mut pills);
        by_class(&root, "episode-list", &mut lists);
        let ep_list = lists.remove(0);
        assert!(badges[0].is_visible() && !badges[1].is_visible());
        let btns: Vec<_> = pills
            .into_iter()
            .map(|w| w.downcast::<gtk::ToggleButton>().unwrap())
            .collect();
        assert!(btns[1].is_active());

        // Settle layout at a tall desktop viewport (1280x1000, where Editorial's
        // bottom-anchored top_spacer is active) and flush any initial short-viewport CSS pass.
        let settle_layout = || {
            for _ in 0..3 {
                win.allocate(1280, 1000, -1, None);
                view.widget.allocate(1280, 1000, -1, None);
                pump();
            }
        };
        settle_layout();
        btns[0].queue_resize();
        ep_list.queue_resize();
        settle_layout();
        let pills_y_before = btns[0].compute_bounds(&root).unwrap().y();
        let list_h_before = ep_list.compute_bounds(&root).unwrap().height();
        assert!(list_h_before > 0.0);

        // Switch to uncached non-adjacent season-5 while its HTTP response is gated.
        btns[4].set_active(true);
        wait(&|| ep_reqs().iter().any(|r| r.contains("seasonId=season-5")));
        settle_layout();
        let pills_y_loading = btns[0].compute_bounds(&root).unwrap().y();
        let list_h_loading = ep_list.compute_bounds(&root).unwrap().height();
        assert!(
            ep_list.is_visible(),
            "episode list must stay visible while loading"
        );
        assert_eq!(crate::ui::children(&ep_list).len(), 2);
        assert!((ep_list.opacity() - 0.45).abs() < 0.01);
        assert!(!ep_list.is_sensitive());
        assert!(
            (list_h_loading - list_h_before).abs() < 0.5,
            "episode container height collapsed while loading: before={list_h_before}, loading={list_h_loading}"
        );
        assert!(
            (pills_y_loading - pills_y_before).abs() < 0.5,
            "season pills shifted vertically during uncached season switch: before={pills_y_before}, loading={pills_y_loading}"
        );

        // Release season-5: swaps atomically with full opacity and 0-RTT switch back to season-2.
        gate.notify.notify_one();
        wait(&|| ep_list.opacity() >= 0.99 && ep_list.is_sensitive());
        settle_layout();
        assert!(ep_list.is_visible() && crate::ui::children(&ep_list).len() == 2);
        let pills_y_after = btns[0].compute_bounds(&root).unwrap().y();
        assert!(
            (pills_y_after - pills_y_before).abs() < 0.5,
            "season pills shifted after swap: before={pills_y_before}, after={pills_y_after}"
        );
        let reqs_after_s5 = ep_reqs().len();
        btns[1].set_active(true);
        btns[4].set_active(true);
        assert_eq!(ep_reqs().len(), reqs_after_s5);

        // Quiet adjacent prefetch warms season-4 in the background for 0-RTT switching.
        wait(&|| ep_reqs().iter().any(|r| r.contains("seasonId=season-4")));
        for _ in 0..8 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        btns[3].set_active(true);
        pump();
        assert_eq!(
            ep_reqs()
                .iter()
                .filter(|r| r.contains("seasonId=season-4"))
                .count(),
            1
        );
        assert!(ep_list.opacity() >= 0.99 && ep_list.is_sensitive());
        assert_eq!(crate::ui::children(&ep_list).len(), 2);

        // S1: refresh preserves existing season pills and keeps unloaded tab clicks working.
        let reqs_before_refresh = ep_reqs().len();
        view.refresh("show-lazy", "Show");
        wait(&|| ep_reqs().len() > reqs_before_refresh);
        for _ in 0..8 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        btns[0].set_active(true);
        wait(&|| ep_reqs().iter().any(|r| r.contains("seasonId=season-1")));
        wait(&|| ep_list.opacity() >= 0.99 && ep_list.is_sensitive());
        assert_eq!(crate::ui::children(&ep_list).len(), 2);

        srv.handle.abort();
        win.close();
        let _ = std::fs::remove_dir_all(&cache_root);
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn clean_series_view_lazy_loads_active_season_and_caches_tab_switches() {
        assert_gtk_lazy_series(false);
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn editorial_series_view_lazy_loads_active_season_and_caches_tab_switches() {
        assert_gtk_lazy_series(true);
    }
}
