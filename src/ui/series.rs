use std::collections::HashMap;

use adw::gtk;

use crate::api::models::{jellyfin_ids_equal, BaseItemDto, UserDataChangeItem};
use crate::api::{Api, Session};
use crate::ui::cache::{self, CacheScope};
use crate::ui::card;
use crate::ui::detail::DetailSeed;
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::media::fully_watched;
use crate::ui::{runtime, Navigate, Play};

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct SeriesCache {
    pub series: BaseItemDto,
    pub seasons: Vec<BaseItemDto>,
    #[serde(default)]
    pub next_up: Option<BaseItemDto>,
    pub episodes: HashMap<String, Vec<BaseItemDto>>,
    #[serde(default)]
    pub episodes_fetched: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeriesDelta {
    Unchanged,
    EpisodesUpdated,
    SeriesRootChanged,
}

#[derive(Default)]
pub(crate) struct SeriesCacheState {
    pub series: Option<BaseItemDto>,
    pub episodes_by_season: HashMap<String, Vec<BaseItemDto>>,
    pub all_episodes_loaded: bool,
}

impl SeriesCacheState {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn season_episodes(&self, season_id: &str) -> Option<Vec<BaseItemDto>> {
        (self.all_episodes_loaded || self.episodes_by_season.contains_key(season_id)).then(|| {
            self.episodes_by_season
                .get(season_id)
                .cloned()
                .unwrap_or_default()
        })
    }

    pub fn episode_seed(&self, seasons: &[BaseItemDto], episode_id: &str) -> Option<DetailSeed> {
        let item = self
            .episodes_by_season
            .values()
            .flatten()
            .find(|ep| {
                ep.id
                    .as_deref()
                    .is_some_and(|id| jellyfin_ids_equal(id, episode_id))
            })?
            .clone();
        let season = self
            .all_episodes_loaded
            .then(|| {
                let sid = item
                    .season_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| item.parent_id.as_deref().filter(|s| !s.is_empty()))?;
                let eps = self
                    .episodes_by_season
                    .iter()
                    .find(|(id, _)| jellyfin_ids_equal(id, sid))
                    .map(|(_, eps)| eps.clone())?;
                let name = seasons
                    .iter()
                    .find(|s| {
                        s.id.as_deref()
                            .is_some_and(|id| jellyfin_ids_equal(id, sid))
                    })
                    .and_then(|s| s.name.clone());
                Some((sid.to_string(), name, eps))
            })
            .flatten();
        Some(DetailSeed {
            item: Some(item),
            season,
        })
    }

    pub fn set_watched(&mut self, episode_id: Option<&str>, watched: bool) {
        for ep in self.episodes_by_season.values_mut().flatten() {
            if episode_id
                .is_none_or(|t| ep.id.as_deref().is_some_and(|id| jellyfin_ids_equal(id, t)))
            {
                let ud = ep.user_data.get_or_insert_default();
                ud.played = Some(watched);
                if watched {
                    ud.playback_position_ticks = Some(0);
                }
            }
        }
        if episode_id.is_none() {
            if let Some(series) = self.series.as_mut() {
                series.user_data.get_or_insert_default().played = Some(watched);
            }
        }
    }

    pub fn apply_user_data_updates(
        &mut self,
        updates: &[UserDataChangeItem],
        episode_state: &mut [BaseItemDto],
    ) -> SeriesDelta {
        let mut matched = false;
        for ep in self
            .episodes_by_season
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
            return SeriesDelta::EpisodesUpdated;
        }
        if self
            .series
            .as_ref()
            .and_then(|s| s.id.as_deref())
            .is_some_and(|sid| updates.iter().any(|u| jellyfin_ids_equal(&u.item_id, sid)))
        {
            SeriesDelta::SeriesRootChanged
        } else {
            SeriesDelta::Unchanged
        }
    }

    pub fn persist(&self, api: &Api, seasons: &[BaseItemDto], episodes: &[BaseItemDto]) {
        let (Some(series), Some(scope)) = (
            self.series.clone(),
            CacheScope::from_session(&api.snapshot()),
        ) else {
            return;
        };
        let Some(id) = series.id.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        let snapshot = SeriesCache {
            series,
            seasons: seasons.to_vec(),
            next_up: compute_next_up_episode(episodes),
            episodes: self.episodes_by_season.clone(),
            episodes_fetched: self.all_episodes_loaded,
        };
        runtime().spawn(async move {
            cache::write_json(&scope, "series", &[&id], snapshot).await;
        });
    }
}

pub(crate) fn episodes_by_season(episodes: Vec<BaseItemDto>) -> HashMap<String, Vec<BaseItemDto>> {
    let mut grouped: HashMap<String, Vec<BaseItemDto>> = HashMap::new();
    for ep in episodes {
        let season_id = ep
            .season_id
            .clone()
            .filter(|id| !id.is_empty())
            .or_else(|| ep.parent_id.clone().filter(|id| !id.is_empty()));
        if let Some(season_id) = season_id {
            grouped.entry(season_id).or_default().push(ep);
        }
    }
    grouped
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

pub(crate) type SeriesActionTarget = (String, String, String);

/// Compute derived series watch state: `(all_watched, cta_target, active_season_summary)`.
pub(crate) fn derive_series_watch_state(
    episodes: &[BaseItemDto],
    active_ids: &[String],
) -> (bool, Option<SeriesActionTarget>, Option<(usize, usize)>) {
    let all_watched = !episodes.is_empty() && episodes.iter().all(fully_watched);
    let (ep, rewatch) = match compute_next_up_episode(episodes) {
        Some(ep) => (Some(ep), false),
        None => {
            let mut sorted: Vec<&BaseItemDto> = episodes.iter().collect();
            sorted.sort_by_key(|e| {
                (
                    e.parent_index_number.unwrap_or(0),
                    e.index_number.unwrap_or(0),
                )
            });
            match sorted.iter().copied().find(|e| !fully_watched(e)) {
                Some(ep) => (Some(ep.clone()), false),
                None => (sorted.first().copied().cloned(), true),
            }
        }
    };
    let target = ep.map(|ep| {
        let ep_label = card::episode_label(&ep);
        let has_progress = !rewatch
            && !fully_watched(&ep)
            && ep
                .user_data
                .as_ref()
                .and_then(|u| u.playback_position_ticks)
                .is_some_and(|t| t > 0);
        let label = if rewatch {
            "Rewatch".to_string()
        } else if has_progress {
            format!("Resume: {ep_label}")
        } else {
            format!("Next up: {ep_label}")
        };
        (
            ep.id.unwrap_or_default(),
            ep.name.unwrap_or_default(),
            label,
        )
    });
    let summary = (!active_ids.is_empty()).then(|| {
        let watched = episodes
            .iter()
            .filter(|ep| {
                ep.id
                    .as_deref()
                    .is_some_and(|id| active_ids.iter().any(|a| a == id))
                    && fully_watched(ep)
            })
            .count();
        (active_ids.len(), watched)
    });
    (all_watched, target, summary)
}

pub(crate) fn spawn_series_load(
    api: Api,
    session: Session,
    id: String,
    use_cache: bool,
) -> (
    tokio::task::AbortHandle,
    async_channel::Receiver<anyhow::Result<(SeriesCache, bool)>>,
) {
    let (tx, rx) = async_channel::bounded(2);
    let join = runtime().spawn(async move {
        if use_cache {
            if let Some(cached) = read_series_cache(&session, &id).await {
                let _ = tx.send(Ok((cached, true))).await;
            }
        }
        let _ = tx
            .send(
                fetch_series_data(&api, &session, &id)
                    .await
                    .map(|c| (c, false)),
            )
            .await;
    });
    (join.abort_handle(), rx)
}

pub(crate) async fn read_series_cache(session: &Session, id: &str) -> Option<SeriesCache> {
    let scope = CacheScope::from_session(session)?;
    cache::read_json::<SeriesCache>(&scope, "series", &[id])
        .await
        .filter(|cache| cache.episodes_fetched)
}

pub(crate) async fn fetch_series_data(
    api: &Api,
    session: &Session,
    id: &str,
) -> anyhow::Result<SeriesCache> {
    let (series, seasons, episodes) = tokio::try_join!(
        api.item(id, crate::api::FIELD_DETAIL),
        api.seasons(id),
        api.episodes(id, None),
    )?;
    let cache = SeriesCache {
        series,
        seasons,
        next_up: compute_next_up_episode(&episodes),
        episodes: episodes_by_season(episodes),
        episodes_fetched: true,
    };
    if let Some(scope) = CacheScope::from_session(session) {
        cache::write_json(&scope, "series", &[id], cache.clone()).await;
    }
    Ok(cache)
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
mod series_cache_tests {
    use super::*;
    use crate::api::models::UserDataDto;
    use crate::api::session_contract_tests::{read_request, respond};
    use crate::api::Client;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[test]
    fn series_cache_no_empty_season_bust_in_memory_switches_and_deltas() {
        let _guard = crate::ui::cache::tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("plenka-series-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let prev = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", &root);

        runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let seen_srv = seen.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let paths = seen_srv.clone();
                    tokio::spawn(async move {
                        let req = read_request(&mut sock).await;
                        paths.lock().unwrap().push(req.target.clone());
                        let body = match req.target.as_str() {
                            t if t.starts_with("/Users/u/Items/show-1") => {
                                r#"{"Id":"show-1","Name":"Show","Type":"Series"}"#
                            }
                            t if t.starts_with("/Shows/show-1/Seasons") => {
                                r#"{"Items":[{"Id":"s1","IndexNumber":1},{"Id":"s2","IndexNumber":2},{"Id":"s3","IndexNumber":3}]}"#
                            }
                            t if t.starts_with("/Shows/show-1/Episodes") => {
                                r#"{"Items":[{"Id":"sp","Type":"Episode","SeasonId":"s0","ParentIndexNumber":0,"IndexNumber":1,"UserData":{"Played":false}},{"Id":"e1","Type":"Episode","SeasonId":"s1","ParentIndexNumber":1,"IndexNumber":1,"UserData":{"Played":true}},{"Id":"e2","Type":"Episode","SeasonId":"s2","ParentIndexNumber":2,"IndexNumber":1,"UserData":{"Played":false,"PlaybackPositionTicks":90000000}}]}"#
                            }
                            other => panic!("unexpected request: {other}"),
                        };
                        respond(&mut sock, body).await;
                    });
                }
            });

            let (api, _) = Api::new(Client::new(&base, "dev".into()));
            let mut session = api.snapshot();
            session.user_id = Some("u".into());
            session.token = Some("tok".into());
            api.set_session(session.clone());

            let first = fetch_series_data(&api, &session, "show-1").await.unwrap();
            assert_eq!(first.seasons.len(), 3);
            assert_eq!(first.next_up.as_ref().and_then(|e| e.id.as_deref()), Some("e2"));
            assert_eq!(seen.lock().unwrap().len(), 3);
            assert!(seen.lock().unwrap().iter().all(|p| !p.contains("/Shows/NextUp")));
            // Disk cache hits (0 HTTP calls) despite empty season s3.
            assert_eq!(read_series_cache(&session, "show-1").await, Some(first.clone()));
            assert_eq!(seen.lock().unwrap().len(), 3);

            // In-memory SeriesCacheState serves all seasons (including empty s3) with 0 disk reads.
            let mut state = SeriesCacheState {
                series: Some(first.series),
                episodes_by_season: first.episodes,
                all_episodes_loaded: first.episodes_fetched,
            };
            assert_eq!(state.season_episodes("s1").unwrap().len(), 1);
            let mut s2 = state.season_episodes("s2").unwrap();
            assert_eq!(s2.len(), 1);
            assert!(state.season_episodes("s3").unwrap().is_empty());
            assert_eq!(
                derive_series_watch_state(&s2, &["e2".into()]),
                (
                    false,
                    Some(("e2".into(), "".into(), "Resume: S2E01".into())),
                    Some((1, 0))
                )
            );
            let ep_delta = [UserDataChangeItem {
                item_id: "E2".into(),
                user_data: UserDataDto { played: Some(true), playback_position_ticks: Some(0), ..Default::default() },
            }];
            assert_eq!(state.apply_user_data_updates(&ep_delta, &mut s2), SeriesDelta::EpisodesUpdated);
            assert_eq!(s2[0].user_data.as_ref().and_then(|u| u.played), Some(true));
            assert_eq!(
                derive_series_watch_state(&s2, &["e2".into()]).1.unwrap().2,
                "Rewatch"
            );
            // All regular episodes watched, special unwatched -> falls back to unwatched special.
            let mut with_special = s2.clone();
            with_special.extend(state.season_episodes("s0").unwrap());
            assert_eq!(
                derive_series_watch_state(&with_special, &["e2".into()])
                    .1
                    .unwrap()
                    .0,
                "sp"
            );
            let root_delta = [UserDataChangeItem {
                item_id: "show-1".into(),
                user_data: UserDataDto { played: Some(false), ..Default::default() },
            }];
            assert_eq!(state.apply_user_data_updates(&root_delta, &mut s2), SeriesDelta::SeriesRootChanged);
            server.abort();
        });

        match prev {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
