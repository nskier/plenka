use std::collections::HashSet;

use adw::gtk;

use crate::api::models::BaseItemDto;
use crate::api::{Api, Session};
use crate::ui::cache::{self, CacheScope};
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::{runtime, Navigate, Play};

pub const CONTINUE_SECTION: &str = crate::ui::clean::home::CONTINUE_SECTION;
pub const NEXT_SECTION: &str = crate::ui::clean::home::NEXT_SECTION;

pub(crate) const HOME_CACHE_NAMESPACE: &str = "home";
pub(crate) const HOME_VIEWS_KEY: &[&str] = &["views"];
pub(crate) const HOME_SHELVES_KEY: &[&str] = &["shelves"];
pub(crate) type LatestViewSpec = (String, String, Option<String>);

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct CachedLatestShelf {
    pub library_id: String,
    pub title: String,
    pub items: Vec<BaseItemDto>,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct HomeCache {
    pub continue_watching: Vec<BaseItemDto>,
    pub next_up: Vec<BaseItemDto>,
    pub latest: Vec<CachedLatestShelf>,
}

pub(crate) enum ShelfAction {
    Render(Vec<BaseItemDto>),
    Keep,
    Empty,
}

impl HomeCache {
    pub fn has_landscape(&self, is_continue: bool) -> bool {
        !(if is_continue {
            &self.continue_watching
        } else {
            &self.next_up
        })
        .is_empty()
    }

    pub fn has_latest(&self, library_id: &str) -> bool {
        self.latest
            .iter()
            .any(|s| s.library_id == library_id && !s.items.is_empty())
    }

    pub fn prepare_latest_views(
        &mut self,
        views: Vec<BaseItemDto>,
    ) -> (HashSet<String>, Vec<LatestViewSpec>) {
        let specs: Vec<_> = views
            .into_iter()
            .filter(|v| {
                matches!(
                    v.collection_type
                        .as_deref()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "movies" | "tvshows"
                )
            })
            .filter_map(|v| {
                Some((
                    v.id.filter(|id| !id.is_empty())?,
                    v.name.unwrap_or_default(),
                    v.collection_type,
                ))
            })
            .collect();
        let keep: HashSet<String> = specs.iter().map(|(id, _, _)| id.clone()).collect();
        self.latest.retain(|s| keep.contains(&s.library_id));
        (keep, specs)
    }

    pub fn handle_landscape(
        &mut self,
        is_continue: bool,
        result: anyhow::Result<Vec<BaseItemDto>>,
        session: &Session,
    ) -> ShelfAction {
        let slot = if is_continue {
            &mut self.continue_watching
        } else {
            &mut self.next_up
        };
        let Ok(items) = result else {
            return if slot.is_empty() {
                ShelfAction::Empty
            } else {
                ShelfAction::Keep
            };
        };
        if !slot.is_empty() && *slot == items {
            return ShelfAction::Keep;
        }
        *slot = items.clone();
        persist_home_cache(session, self);
        if items.is_empty() {
            ShelfAction::Empty
        } else {
            ShelfAction::Render(items)
        }
    }

    pub fn handle_latest(
        &mut self,
        library_id: &str,
        title: String,
        result: anyhow::Result<Vec<BaseItemDto>>,
        session: &Session,
    ) -> ShelfAction {
        let Ok(items) = result else {
            return if self.has_latest(library_id) {
                ShelfAction::Keep
            } else {
                ShelfAction::Empty
            };
        };
        if let Some(slot) = self.latest.iter_mut().find(|s| s.library_id == library_id) {
            if !slot.items.is_empty() && slot.items == items {
                return ShelfAction::Keep;
            }
            slot.title = title;
            slot.items = items.clone();
        } else {
            self.latest.push(CachedLatestShelf {
                library_id: library_id.to_string(),
                title,
                items: items.clone(),
            });
        }
        persist_home_cache(session, self);
        if items.is_empty() {
            ShelfAction::Empty
        } else {
            ShelfAction::Render(items)
        }
    }
}

fn persist_home_cache(session: &Session, snapshot: &HomeCache) {
    let Some(scope) = CacheScope::from_session(session) else {
        return;
    };
    let snapshot = snapshot.clone();
    runtime().spawn(async move {
        cache::write_json(&scope, HOME_CACHE_NAMESPACE, HOME_SHELVES_KEY, snapshot).await;
    });
}

enum HomeViewInner {
    Clean(crate::ui::clean::home::HomeView),
    Editorial(crate::ui::editorial::home::HomeView),
}

pub struct HomeView {
    pub widget: gtk::Box,
    inner: HomeViewInner,
}

impl HomeView {
    pub fn new(api: Api, editorial: bool) -> Self {
        if editorial {
            let view = crate::ui::editorial::home::HomeView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: HomeViewInner::Editorial(view),
            }
        } else {
            let view = crate::ui::clean::home::HomeView::new(api);
            let widget = view.widget.clone();
            Self {
                widget,
                inner: HomeViewInner::Clean(view),
            }
        }
    }

    pub fn palette_page(&self) -> Option<&MediaPage> {
        match &self.inner {
            HomeViewInner::Clean(_) => None,
            HomeViewInner::Editorial(view) => Some(view.page()),
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_open_item(cb),
            HomeViewInner::Editorial(view) => view.set_open_item(cb),
        }
    }

    pub fn set_play_item(&self, cb: Play) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_play_item(cb),
            HomeViewInner::Editorial(view) => view.set_play_item(cb),
        }
    }

    pub fn set_section_preferences(&self, order: Vec<String>, hidden: Vec<String>) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_section_preferences(order, hidden),
            HomeViewInner::Editorial(view) => view.set_section_preferences(order, hidden),
        }
    }

    pub fn set_use_episode_images(&self, enabled: bool) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.set_use_episode_images(enabled),
            HomeViewInner::Editorial(view) => view.set_use_episode_images(enabled),
        }
    }

    pub(crate) fn hydrate_from_cache(&self, cache: HomeCache) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.hydrate_from_cache(cache),
            HomeViewInner::Editorial(view) => view.hydrate_from_cache(cache),
        }
    }

    pub fn refresh_with_views(&self, views: Option<Vec<BaseItemDto>>) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh_with_views(views),
            HomeViewInner::Editorial(view) => view.refresh_with_views(views),
        }
    }

    pub fn refresh_latest_shelves(&self, views: Vec<BaseItemDto>) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh_latest_shelves(views),
            HomeViewInner::Editorial(view) => view.refresh_latest_shelves(views),
        }
    }

    pub fn refresh_user_data_shelves(&self) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh_user_data_shelves(),
            HomeViewInner::Editorial(view) => view.refresh_user_data_shelves(),
        }
    }

    pub fn clear(&self) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.clear(),
            HomeViewInner::Editorial(view) => view.clear(),
        }
    }
}
