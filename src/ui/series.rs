use std::collections::HashMap;

use adw::gtk;
use tokio::task::AbortHandle;

use crate::api::models::{items_content_eq, jellyfin_ids_equal, BaseItemDto, UserDataChangeItem};
use crate::api::{Api, FIELD_DETAIL};
use crate::ui::cache::{self, CacheScope};
use crate::ui::detail::DetailSeed;
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::media::fully_watched;
use crate::ui::{runtime, Navigate, Play};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeriesDelta {
    Unchanged,
    EpisodesUpdated,
    SeriesRootChanged,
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

#[derive(Clone, Debug, Default)]
pub(crate) struct SeriesBundle {
    pub series: BaseItemDto,
    pub seasons: Vec<BaseItemDto>,
    pub next_up: Vec<BaseItemDto>,
    pub episodes: HashMap<String, Vec<BaseItemDto>>,
}

impl SeriesBundle {
    pub fn content_eq(&self, other: &Self) -> bool {
        self.series.content_eq(&other.series)
            && items_content_eq(&self.seasons, &other.seasons)
            && items_content_eq(&self.next_up, &other.next_up)
            && self.episodes.len() == other.episodes.len()
            && self.episodes.iter().all(|(k, v)| {
                other
                    .episodes
                    .get(k)
                    .is_some_and(|ov| items_content_eq(v, ov))
            })
    }

    pub fn episode_seed(&self, episode_id: &str) -> Option<DetailSeed> {
        let item = self
            .episodes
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
                .episodes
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

    pub fn apply_user_data_updates(
        &mut self,
        updates: &[UserDataChangeItem],
        episode_state: &mut [BaseItemDto],
    ) -> SeriesDelta {
        let mut matched = false;
        for ep in self
            .episodes
            .values_mut()
            .flatten()
            .chain(episode_state.iter_mut())
        {
            if let Some(id) = ep.id.as_deref() {
                if let Some(delta) = updates.iter().find(|u| jellyfin_ids_equal(&u.item_id, id)) {
                    ep.user_data = Some(delta.user_data.clone());
                    matched = true;
                }
            }
        }
        if matched {
            let all_eps: Vec<BaseItemDto> = self.episodes.values().flatten().cloned().collect();
            self.next_up = compute_next_up_episode(&all_eps).into_iter().collect();
            return SeriesDelta::EpisodesUpdated;
        }
        if self
            .series
            .id
            .as_deref()
            .is_some_and(|sid| updates.iter().any(|u| jellyfin_ids_equal(&u.item_id, sid)))
        {
            SeriesDelta::SeriesRootChanged
        } else {
            SeriesDelta::Unchanged
        }
    }
}

fn played_at(ep: &BaseItemDto) -> &str {
    ep.user_data
        .as_ref()
        .and_then(|u| u.last_played_date.as_deref())
        .unwrap_or("")
}

/// Compute Next Up / Resume directly from loaded episodes (avoids global NextUp(100)).
pub(crate) fn compute_next_up_episode(episodes: &[BaseItemDto]) -> Option<BaseItemDto> {
    let has_regular = episodes
        .iter()
        .any(|ep| ep.parent_index_number.unwrap_or(1) > 0);
    let mut ordered: Vec<&BaseItemDto> = episodes
        .iter()
        .filter(|ep| !has_regular || ep.parent_index_number.unwrap_or(1) > 0)
        .collect();
    ordered.sort_by_key(|ep| {
        (
            ep.parent_index_number.unwrap_or(0),
            ep.index_number.unwrap_or(0),
        )
    });

    if let Some(ep) = ordered
        .iter()
        .copied()
        .filter(|ep| {
            !fully_watched(ep)
                && ep
                    .user_data
                    .as_ref()
                    .and_then(|u| u.playback_position_ticks)
                    .is_some_and(|t| t > 0)
        })
        .max_by(|a, b| played_at(a).cmp(played_at(b)))
    {
        return Some(ep.clone());
    }
    if let Some((idx, _)) = ordered
        .iter()
        .enumerate()
        .filter(|(_, ep)| fully_watched(ep))
        .max_by(|(ia, a), (ib, b)| played_at(a).cmp(played_at(b)).then_with(|| ia.cmp(ib)))
    {
        if let Some(next) = ordered.iter().skip(idx + 1).find(|ep| !fully_watched(ep)) {
            return Some((*next).clone());
        }
    }
    ordered.into_iter().find(|ep| !fully_watched(ep)).cloned()
}

pub(crate) enum SeriesEvent {
    Preview(BaseItemDto),
    Bundle(SeriesBundle),
    Done,
    Error,
}

pub(crate) fn episodes_by_season(episodes: Vec<BaseItemDto>) -> HashMap<String, Vec<BaseItemDto>> {
    let mut grouped: HashMap<String, Vec<BaseItemDto>> = HashMap::new();
    for episode in episodes {
        if let Some(season_id) = episode
            .season_id
            .clone()
            .or_else(|| episode.parent_id.clone())
            .filter(|id| !id.is_empty())
        {
            grouped.entry(season_id).or_default().push(episode);
        }
    }
    for eps in grouped.values_mut() {
        eps.sort_by_key(|ep| ep.index_number.unwrap_or(0));
    }
    grouped
}

pub(crate) fn spawn_series_load(
    api: &Api,
    series_id: &str,
    force_refresh: bool,
) -> (async_channel::Receiver<SeriesEvent>, AbortHandle) {
    let (session, generation) = api.snapshot_with_generation();
    let scope = CacheScope::from_session(&session);
    let api = api.clone();
    let id = series_id.to_string();
    let (tx, rx) = async_channel::bounded(4);

    let join = runtime().spawn(async move {
        if let Some(sc) = scope.clone() {
            let sid = id.clone();
            let cached = cache::with_store(move |s| {
                let series = s.get_item(&sc, &sid)?;
                let seasons = s.get_collection(&sc, &format!("seasons:{sid}"))?;
                let eps = s.get_collection(&sc, &format!("series_episodes:{sid}"))?;
                let next_up = s.get_collection(&sc, "home:next_up")?;
                Ok((series, seasons, eps, next_up))
            })
            .await;

            if let Some((Some(series), seasons, eps, next_up)) = cached {
                match (seasons, eps) {
                    (Some(seasons), Some(eps))
                        if seasons.items.is_empty() || !eps.items.is_empty() =>
                    {
                        let filtered_next = next_up
                            .map(|n| {
                                n.items
                                    .into_iter()
                                    .filter(|ep| ep.series_id.as_deref() == Some(&id))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let bundle = SeriesBundle {
                            series: series.item,
                            seasons: seasons.items,
                            next_up: filtered_next,
                            episodes: episodes_by_season(eps.items),
                        };
                        let _ = tx.send(SeriesEvent::Bundle(bundle)).await;
                        let min_ts = series
                            .updated_at_ms
                            .min(seasons.updated_at_ms)
                            .min(eps.updated_at_ms);
                        if !force_refresh && series.is_detail && cache::is_fresh(min_ts) {
                            let _ = tx.send(SeriesEvent::Done).await;
                            return;
                        }
                    }
                    _ => {
                        let _ = tx.send(SeriesEvent::Preview(series.item)).await;
                    }
                }
            }
        }

        if api.generation() != generation {
            return;
        }
        match tokio::try_join!(
            api.item(&id, FIELD_DETAIL),
            api.seasons(&id),
            api.episodes(&id, None),
        ) {
            Ok((series, seasons, episodes)) => {
                if api.generation() != generation {
                    return;
                }
                let next_up: Vec<BaseItemDto> =
                    compute_next_up_episode(&episodes).into_iter().collect();
                if let Some(sc) = scope {
                    let (sid, sr, sn, eps) = (
                        id.clone(),
                        series.clone(),
                        seasons.clone(),
                        episodes.clone(),
                    );
                    let _ = cache::with_store(move |s| {
                        s.save_series_bundle(&sc, &sid, &sr, &sn, &eps, None)
                    })
                    .await;
                }
                let _ = tx
                    .send(SeriesEvent::Bundle(SeriesBundle {
                        series,
                        seasons,
                        next_up,
                        episodes: episodes_by_season(episodes),
                    }))
                    .await;
                let _ = tx.send(SeriesEvent::Done).await;
            }
            Err(_) => {
                let _ = tx.send(SeriesEvent::Error).await;
            }
        }
    });
    (rx, join.abort_handle())
}

pub(crate) fn spawn_season_episodes_load(
    api: &Api,
    series_id: &str,
    season_id: &str,
) -> (
    async_channel::Receiver<anyhow::Result<Vec<BaseItemDto>>>,
    AbortHandle,
) {
    let (session, generation) = api.snapshot_with_generation();
    let scope = CacheScope::from_session(&session);
    let api = api.clone();
    let series_id = series_id.to_string();
    let season_id = season_id.to_string();
    let (tx, rx) = async_channel::bounded(1);

    let join = runtime().spawn(async move {
        if let Some(sc) = scope.clone() {
            let key = format!("episodes:{season_id}");
            if let Some(snap) = cache::with_store(move |s| s.get_collection(&sc, &key))
                .await
                .flatten()
            {
                let _ = tx.send(Ok(snap.items)).await;
                return;
            }
        }
        let res = api.episodes(&series_id, Some(&season_id)).await;
        if let (Ok(items), Some(sc)) = (&res, scope) {
            if api.generation() == generation {
                let (items, key) = (items.clone(), format!("episodes:{season_id}"));
                let _ =
                    cache::with_store(move |s| s.save_bundle(&sc, &[], &[(&key, &items)])).await;
            }
        }
        let _ = tx.send(res).await;
    });
    (rx, join.abort_handle())
}

pub(crate) async fn mark_watched_with_cache(
    api: &Api,
    generation: u64,
    item_id: &str,
    watched: bool,
) -> anyhow::Result<()> {
    let (session, cur_gen) = api.snapshot_with_generation();
    if cur_gen != generation {
        anyhow::bail!("session changed");
    }
    let user_data = api.mark_watched(item_id, watched).await?;
    if api.generation() == generation {
        if let Some(sc) = CacheScope::from_session(&session) {
            let (id, ud) = (item_id.to_string(), user_data);
            let _ = cache::with_store(move |s| s.apply_user_data_updates(&sc, &[(id, ud)])).await;
        }
    }
    Ok(())
}
