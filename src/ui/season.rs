use std::cell::RefCell;
use std::rc::Rc;

use adw::{glib, gtk};

use crate::api::models::{items_content_eq, BaseItemDto};
use crate::api::{Api, FIELD_DETAIL};
use crate::ui::cache::{self, CacheScope};
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::{runtime, Navigate};

enum SeasonViewInner {
    Clean(crate::ui::clean::season::SeasonView),
    Editorial(crate::ui::editorial::season::SeasonView),
}

pub struct SeasonView {
    pub widget: gtk::Box,
    inner: SeasonViewInner,
}

impl SeasonView {
    pub fn new(api: Api, editorial: bool) -> Self {
        if editorial {
            let view = crate::ui::editorial::season::SeasonView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: SeasonViewInner::Editorial(view),
            }
        } else {
            let view = crate::ui::clean::season::SeasonView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: SeasonViewInner::Clean(view),
            }
        }
    }

    pub fn palette_page(&self) -> Option<&MediaPage> {
        match &self.inner {
            SeasonViewInner::Clean(_) => None,
            SeasonViewInner::Editorial(view) => Some(view.page()),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        match &self.inner {
            SeasonViewInner::Clean(view) => view.set_open_item(cb),
            SeasonViewInner::Editorial(view) => view.set_open_item(cb),
        }
    }

    pub fn load(&self, season_id: &str, name: &str) {
        match &self.inner {
            SeasonViewInner::Clean(view) => view.load(season_id, name),
            SeasonViewInner::Editorial(view) => view.load(season_id, name),
        }
    }

    pub fn refresh(&self, season_id: &str, name: &str) {
        match &self.inner {
            SeasonViewInner::Clean(view) => view.refresh(season_id, name),
            SeasonViewInner::Editorial(view) => view.refresh(season_id, name),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SeasonBundle {
    pub season: BaseItemDto,
    pub series: BaseItemDto,
    pub episodes: Vec<BaseItemDto>,
}

impl SeasonBundle {
    pub fn content_eq(&self, other: &Self) -> bool {
        self.season.content_eq(&other.season)
            && self.series.content_eq(&other.series)
            && items_content_eq(&self.episodes, &other.episodes)
    }
}

pub(crate) type RenderedSeason = Rc<RefCell<Option<(String, SeasonBundle)>>>;

pub(crate) fn run_season_load(
    api: &Api,
    season_id: &str,
    force_refresh: bool,
    spinner: gtk::Spinner,
    rendered: RenderedSeason,
    is_current: impl Fn(&Api) -> bool + 'static,
    mut on_bundle: impl FnMut(SeasonBundle) + 'static,
) {
    let (session, generation) = api.snapshot_with_generation();
    let scope = CacheScope::from_session(&session);
    let (api_bg, api_ui, sid_bg, sid_ui) = (
        api.clone(),
        api.clone(),
        season_id.to_string(),
        season_id.to_string(),
    );
    let (tx, rx) = async_channel::bounded::<Option<Box<SeasonBundle>>>(3);

    runtime().spawn(async move {
        let mut known_series_id: Option<String> = None;
        if let Some(sc) = scope.clone() {
            let sid = sid_bg.clone();
            let cached = cache::with_store(move |s| {
                let season = s.get_item(&sc, &sid)?;
                let series_id = season.as_ref().and_then(|c| {
                    c.item
                        .series_id
                        .clone()
                        .or_else(|| c.item.parent_id.clone())
                });
                let series = match series_id.as_deref() {
                    Some(id) => s.get_item(&sc, id)?,
                    None => None,
                };
                Ok((
                    season,
                    series_id,
                    series,
                    s.get_collection(&sc, &format!("episodes:{sid}"))?,
                ))
            })
            .await;

            if let Some((season, series_id, series, episodes)) = cached {
                known_series_id = series_id;
                if let (Some(season), Some(series), Some(mut episodes)) = (season, series, episodes)
                {
                    episodes
                        .items
                        .sort_by_key(|ep| ep.index_number.unwrap_or(0));
                    let _ = tx
                        .send(Some(Box::new(SeasonBundle {
                            season: season.item,
                            series: series.item,
                            episodes: episodes.items,
                        })))
                        .await;
                    let min_ts = season
                        .updated_at_ms
                        .min(series.updated_at_ms)
                        .min(episodes.updated_at_ms);
                    if !force_refresh && cache::is_fresh(min_ts) {
                        let _ = tx.send(None).await;
                        return;
                    }
                }
            }
        }
        if api_bg.generation() != generation {
            return;
        }
        let fetched = if let Some(series_id) = known_series_id {
            tokio::try_join!(
                api_bg.item(&sid_bg, FIELD_DETAIL),
                api_bg.item(&series_id, FIELD_DETAIL),
                api_bg.episodes(&series_id, Some(&sid_bg)),
            )
        } else {
            async {
                let season = api_bg.item(&sid_bg, FIELD_DETAIL).await?;
                let series_id = season
                    .series_id
                    .clone()
                    .or_else(|| season.parent_id.clone())
                    .ok_or_else(|| anyhow::anyhow!("season is missing its series ID"))?;
                let (series, episodes) = tokio::try_join!(
                    api_bg.item(&series_id, FIELD_DETAIL),
                    api_bg.episodes(&series_id, Some(&sid_bg)),
                )?;
                Ok((season, series, episodes))
            }
            .await
        };
        if let Ok((season, series, mut episodes)) = fetched {
            if api_bg.generation() != generation {
                return;
            }
            episodes.sort_by_key(|ep| ep.index_number.unwrap_or(0));
            if let Some(sc) = scope {
                let (key, details, eps) = (
                    format!("episodes:{sid_bg}"),
                    [season.clone(), series.clone()],
                    episodes.clone(),
                );
                let _ =
                    cache::with_store(move |s| s.save_bundle(&sc, &details, &[(&key, &eps)])).await;
            }
            let _ = tx
                .send(Some(Box::new(SeasonBundle {
                    season,
                    series,
                    episodes,
                })))
                .await;
        }
        let _ = tx.send(None).await;
    });

    glib::spawn_future_local(async move {
        while let Ok(msg) = rx.recv().await {
            if !is_current(&api_ui) {
                return;
            }
            spinner.stop();
            let Some(bundle) = msg else {
                continue;
            };
            if rendered
                .borrow()
                .as_ref()
                .is_some_and(|(sid, cur)| sid == &sid_ui && cur.content_eq(&bundle))
            {
                continue;
            }
            *rendered.borrow_mut() = Some((sid_ui.clone(), (*bundle).clone()));
            on_bundle(*bundle);
        }
    });
}
