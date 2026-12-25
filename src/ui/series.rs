use std::collections::HashMap;

use adw::gtk;
use tokio::task::AbortHandle;

use crate::api::models::{items_content_eq, BaseItemDto};
use crate::api::{Api, FIELD_DETAIL};
use crate::ui::cache::{self, CacheScope};
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::{runtime, Navigate, Play};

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
            api.next_up(100),
            api.episodes(&id, None),
        ) {
            Ok((series, seasons, next_up, episodes)) => {
                if api.generation() != generation {
                    return;
                }
                if let Some(sc) = scope {
                    let (sid, sr, sn, eps, nu) = (
                        id.clone(),
                        series.clone(),
                        seasons.clone(),
                        episodes.clone(),
                        next_up.clone(),
                    );
                    let _ = cache::with_store(move |s| {
                        s.save_series_bundle(&sc, &sid, &sr, &sn, &eps, Some(&nu))
                    })
                    .await;
                }
                let filtered_next = next_up
                    .into_iter()
                    .filter(|ep| ep.series_id.as_deref() == Some(&id))
                    .collect();
                let _ = tx
                    .send(SeriesEvent::Bundle(SeriesBundle {
                        series,
                        seasons,
                        next_up: filtered_next,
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
    api.mark_watched(item_id, watched).await?;
    if api.generation() == generation {
        if let Some(sc) = CacheScope::from_session(&session) {
            let id = item_id.to_string();
            let _ = cache::with_store(move |s| s.update_item_watched(&sc, &id, watched)).await;
        }
    }
    Ok(())
}
