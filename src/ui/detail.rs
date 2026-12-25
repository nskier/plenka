use std::collections::HashMap;

use adw::{glib, gtk};

use crate::api::models::{
    items_content_eq, jellyfin_ids_equal, BaseItemDto, UserDataChangeItem, UserDataDto,
};
use crate::api::{Api, FIELD_DETAIL};
use crate::playback::PlaybackManager;
use crate::ui::cache::{self, CacheScope};
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::media::WatchedIndicator;
use crate::ui::{runtime, Navigate, Play};

#[derive(Clone, Default)]
pub(crate) struct DetailSeed {
    pub item: Option<BaseItemDto>,
    pub season: Option<(String, Option<String>, Vec<BaseItemDto>)>,
}

pub(crate) fn find_user_data_update<'a>(
    updates: &'a [UserDataChangeItem],
    item_id: &str,
) -> Option<&'a UserDataDto> {
    (!item_id.is_empty())
        .then(|| {
            updates
                .iter()
                .find(|u| jellyfin_ids_equal(&u.item_id, item_id))
                .map(|u| &u.user_data)
        })
        .flatten()
}

pub(crate) fn sync_season_indicators(
    indicators: &HashMap<String, WatchedIndicator>,
    updates: &[UserDataChangeItem],
) {
    for (id, indicator) in indicators {
        if let Some(ud) = find_user_data_update(updates, id) {
            indicator.set_watched(ud.played.unwrap_or(false));
        }
    }
}

enum DetailViewInner {
    Clean(crate::ui::clean::detail::DetailView),
    Editorial(crate::ui::editorial::detail::DetailView),
}

pub struct DetailView {
    pub widget: gtk::Box,
    inner: DetailViewInner,
}

impl DetailView {
    pub fn new(api: Api, playback: PlaybackManager, editorial: bool) -> Self {
        if editorial {
            let view = crate::ui::editorial::detail::DetailView::new(api, playback);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: DetailViewInner::Editorial(view),
            }
        } else {
            let view = crate::ui::clean::detail::DetailView::new(api, playback);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: DetailViewInner::Clean(view),
            }
        }
    }

    pub fn palette_page(&self) -> Option<&MediaPage> {
        match &self.inner {
            DetailViewInner::Clean(_) => None,
            DetailViewInner::Editorial(view) => Some(view.page()),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.set_open_item(cb),
            DetailViewInner::Editorial(view) => view.set_open_item(cb),
        }
    }

    pub fn set_play_item(&self, cb: Play) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.set_play_item(cb),
            DetailViewInner::Editorial(view) => view.set_play_item(cb),
        }
    }

    pub fn set_play_whole_series(&self, enabled: bool) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.set_play_whole_series(enabled),
            DetailViewInner::Editorial(view) => view.set_play_whole_series(enabled),
        }
    }

    pub fn set_error_sink<F: Fn(String) + 'static>(&self, sink: F) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.set_error_sink(sink),
            DetailViewInner::Editorial(view) => view.set_error_sink(sink),
        }
    }

    pub fn load(&self, item_id: &str, name: &str) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.load(item_id, name),
            DetailViewInner::Editorial(view) => view.load(item_id, name),
        }
    }

    pub fn load_and_play(&self, item_id: &str, name: &str) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.load_and_play(item_id, name),
            DetailViewInner::Editorial(view) => view.load_and_play(item_id, name),
        }
    }

    pub(crate) fn load_with_seed(
        &self,
        item_id: &str,
        name: &str,
        autoplay: bool,
        seed: DetailSeed,
    ) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.load_with_seed(item_id, name, autoplay, seed),
            DetailViewInner::Editorial(view) => view.load_with_seed(item_id, name, autoplay, seed),
        }
    }

    pub fn apply_user_data_updates(&self, updates: &[UserDataChangeItem]) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.apply_user_data_updates(updates),
            DetailViewInner::Editorial(view) => view.apply_user_data_updates(updates),
        }
    }

    pub fn refresh(&self, item_id: &str, name: &str) {
        match &self.inner {
            DetailViewInner::Clean(view) => view.refresh(item_id, name),
            DetailViewInner::Editorial(view) => view.refresh(item_id, name),
        }
    }
}

#[derive(Default)]
pub(crate) struct DetailRenderCache {
    pub item: Option<BaseItemDto>,
    pub season_shelf: Option<(String, Vec<BaseItemDto>)>,
}

impl DetailRenderCache {
    pub fn should_render_item(&mut self, incoming: &BaseItemDto) -> bool {
        if self
            .item
            .as_ref()
            .is_some_and(|cur| cur.content_eq(incoming))
        {
            return false;
        }
        self.item = Some(incoming.clone());
        true
    }

    pub fn should_render_season(&mut self, season_id: &str, episodes: &[BaseItemDto]) -> bool {
        if self
            .season_shelf
            .as_ref()
            .is_some_and(|(sid, cur)| sid == season_id && items_content_eq(cur, episodes))
        {
            return false;
        }
        self.season_shelf = Some((season_id.to_string(), episodes.to_vec()));
        true
    }
}

pub(crate) struct SeasonShelfUpdate {
    pub season_id: String,
    pub season_name: Option<String>,
    pub episodes: Vec<BaseItemDto>,
}

pub(crate) enum DetailEvent {
    Item {
        item: Box<BaseItemDto>,
        allow_autoplay: bool,
    },
    SeasonEpisodes(SeasonShelfUpdate),
    Done,
    Error(String),
}

pub(crate) fn run_detail_load(
    api: &Api,
    item_id: &str,
    force_refresh: bool,
    skip_season_fetch: bool,
    is_current: impl Fn(&Api) -> bool + 'static,
    mut on_event: impl FnMut(DetailEvent) + 'static,
) {
    let (session, generation) = api.snapshot_with_generation();
    let scope = CacheScope::from_session(&session);
    let (api_bg, api_ui, item_id) = (api.clone(), api.clone(), item_id.to_string());
    let (tx, rx) = async_channel::bounded(4);
    runtime().spawn(async move {
        let mut fresh_season: Option<String> = None;
        if let Some(sc) = scope.clone() {
            let id = item_id.clone();
            if let Some(cached) = cache::with_store(move |s| s.get_item(&sc, &id))
                .await
                .flatten()
            {
                let _ = tx
                    .send(DetailEvent::Item {
                        item: Box::new(cached.item.clone()),
                        allow_autoplay: cached.is_detail,
                    })
                    .await;
                if !skip_season_fetch && cached.item.item_type() == "Episode" {
                    if let Some(sid) = cached
                        .item
                        .season_id
                        .clone()
                        .or_else(|| cached.item.parent_id.clone())
                    {
                        let (sc2, key) = (scope.clone().unwrap(), format!("episodes:{sid}"));
                        if let Some(snap) = cache::with_store(move |s| s.get_collection(&sc2, &key))
                            .await
                            .flatten()
                        {
                            if !snap.items.is_empty() {
                                let _ = tx
                                    .send(DetailEvent::SeasonEpisodes(SeasonShelfUpdate {
                                        season_id: sid.clone(),
                                        season_name: cached.item.season_name.clone(),
                                        episodes: snap.items,
                                    }))
                                    .await;
                                if !force_refresh && cache::is_fresh(snap.updated_at_ms) {
                                    fresh_season = Some(sid);
                                }
                            }
                        }
                    }
                }
                if !force_refresh && cached.is_detail && cache::is_fresh(cached.updated_at_ms) {
                    if !skip_season_fetch
                        && cached.item.item_type() == "Episode"
                        && fresh_season.is_none()
                    {
                        fetch_season_episodes(
                            &api_bg,
                            generation,
                            scope.as_ref(),
                            &cached.item,
                            &tx,
                        )
                        .await;
                    }
                    let _ = tx.send(DetailEvent::Done).await;
                    return;
                }
            }
        }
        if api_bg.generation() != generation {
            return;
        }
        match api_bg.item(&item_id, FIELD_DETAIL).await {
            Ok(item) => {
                if api_bg.generation() != generation {
                    return;
                }
                if let Some(sc) = scope.clone() {
                    let to_save = item.clone();
                    let _ = cache::with_store(move |s| s.upsert_items(&sc, &[to_save], true)).await;
                }
                let _ = tx
                    .send(DetailEvent::Item {
                        item: Box::new(item.clone()),
                        allow_autoplay: true,
                    })
                    .await;
                if !skip_season_fetch && item.item_type() == "Episode" {
                    let sid = item.season_id.as_deref().or(item.parent_id.as_deref());
                    if sid.is_some() && fresh_season.as_deref() != sid {
                        fetch_season_episodes(&api_bg, generation, scope.as_ref(), &item, &tx)
                            .await;
                    }
                }
                let _ = tx.send(DetailEvent::Done).await;
            }
            Err(e) => {
                let _ = tx.send(DetailEvent::Error(e.to_string())).await;
            }
        }
    });
    glib::spawn_future_local(async move {
        while let Ok(event) = rx.recv().await {
            if !is_current(&api_ui) {
                return;
            }
            on_event(event);
        }
    });
}

async fn fetch_season_episodes(
    api: &Api,
    generation: u64,
    scope: Option<&CacheScope>,
    item: &BaseItemDto,
    tx: &async_channel::Sender<DetailEvent>,
) {
    let (Some(series_id), Some(season_id)) = (
        item.series_id.clone(),
        item.season_id.clone().or_else(|| item.parent_id.clone()),
    ) else {
        return;
    };
    if api.generation() != generation {
        return;
    }
    if let Ok(episodes) = api.episodes(&series_id, Some(&season_id)).await {
        if api.generation() != generation {
            return;
        }
        if let Some(sc) = scope.cloned() {
            let (eps, key) = (episodes.clone(), format!("episodes:{season_id}"));
            let _ = cache::with_store(move |s| s.save_bundle(&sc, &[], &[(&key, &eps)])).await;
        }
        let _ = tx
            .send(DetailEvent::SeasonEpisodes(SeasonShelfUpdate {
                season_id,
                season_name: item.season_name.clone(),
                episodes,
            }))
            .await;
    }
}

pub(crate) async fn toggle_watched_user_data(
    api: &Api,
    generation: u64,
    item_id: &str,
    watched: bool,
) -> anyhow::Result<UserDataDto> {
    let (session, cur_gen) = api.snapshot_with_generation();
    if cur_gen != generation {
        anyhow::bail!("session changed");
    }
    let user_data = api.mark_watched(item_id, watched).await?;
    if api.generation() != generation {
        anyhow::bail!("session changed");
    }
    if let Some(sc) = CacheScope::from_session(&session) {
        let (id, ud) = (item_id.to_string(), user_data.clone());
        let _ = cache::with_store(move |s| s.apply_user_data_updates(&sc, &[(id, ud)])).await;
    }
    Ok(user_data)
}

pub(crate) fn sort_shelf(shelf: &mut SeasonShelfUpdate) {
    shelf
        .episodes
        .sort_by_key(|ep| ep.index_number.unwrap_or(0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::BaseItemDto;
    use crate::api::session_contract_tests::{read_request, respond};
    use crate::ui::cache::{self, CacheScope};
    use crate::ui::runtime;
    use adw::glib;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn user_data_lookup_normalizes_guid_hyphens() {
        let updates = [UserDataChangeItem {
            item_id: "AABBCCDD-1122-3344-5566-77889900AABB".into(),
            user_data: UserDataDto {
                played: Some(true),
                ..Default::default()
            },
        }];
        assert_eq!(
            find_user_data_update(&updates, "aabbccdd11223344556677889900aabb")
                .and_then(|u| u.played),
            Some(true)
        );
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn load_and_play_triggers_autoplay_on_warm_disk_cache_hit_in_both_modes() {
        adw::init().unwrap();
        let listener = runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let item_id = format!("movie-warm-{}", std::process::id());
        let expected_target = format!("/Items/{item_id}/PlaybackInfo");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = runtime().spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut s, _)) = listener.accept().await {
                if read_request(&mut s).await.target == expected_target {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    respond(&mut s, "{}").await;
                } else {
                    held.push(s);
                }
            }
        });
        let (api, _) = Api::new(crate::api::Client::new(&base, "test".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session.clone());
        let scope = CacheScope::from_session(&session).unwrap();
        let seeded = BaseItemDto {
            id: Some(item_id.clone()),
            name: Some("Warm".into()),
            type_field: Some("Movie".into()),
            ..Default::default()
        };
        let sc = scope.clone();
        runtime().block_on(async move {
            let _ = cache::with_store(move |s| s.upsert_items(&sc, &[seeded], true)).await;
        });
        for (i, editorial) in [false, true].into_iter().enumerate() {
            let view = DetailView::new(api.clone(), PlaybackManager::new(), editorial);
            view.load_and_play(&item_id, "Warm");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let ctx = glib::MainContext::default();
            while std::time::Instant::now() < deadline && hits.load(Ordering::SeqCst) <= i {
                while ctx.pending() {
                    ctx.iteration(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert_eq!(hits.load(Ordering::SeqCst), i + 1);
        }
        server.abort();
        let sc = scope;
        let id = item_id;
        runtime().block_on(async move {
            let _ = cache::with_store(move |s| s.remove_items(&sc, &[id])).await;
        });
    }
}
