use std::collections::HashMap;

use adw::gtk;

use crate::api::models::{jellyfin_ids_equal, BaseItemDto, UserDataChangeItem, UserDataDto};
use crate::api::Api;
use crate::playback::PlaybackManager;
use crate::ui::cache::{self, CacheScope};
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::media::WatchedIndicator;
use crate::ui::{runtime, Navigate, Play};

pub(crate) type TrickplayKey = (String, String, i64, i64);

#[derive(Clone, Default)]
pub(crate) struct DetailSeed {
    pub item: Option<BaseItemDto>,
    pub season: Option<(String, Option<String>, Vec<BaseItemDto>)>,
}

pub(crate) fn trickplay_manifest_key(item: &BaseItemDto) -> Option<TrickplayKey> {
    let trickplay = item.trickplay.as_ref()?;
    let source_id = item
        .media_sources
        .as_ref()
        .and_then(|s| s.first())
        .and_then(|s| s.id.clone())?;
    let by_source = trickplay.get(&source_id)?;
    let width = by_source
        .keys()
        .filter_map(|k| k.parse::<i64>().ok())
        .min_by_key(|w| (*w - 320).abs())?;
    let tile_count = by_source.get(&width.to_string())?.tile_count.unwrap_or(0);
    (tile_count > 0).then(|| {
        (
            item.id.clone().unwrap_or_default(),
            source_id,
            width,
            tile_count,
        )
    })
}

pub(crate) fn persist_detail_cache(api: &Api, item: &BaseItemDto) {
    let (Some(scope), Some(id)) = (
        CacheScope::from_session(&api.snapshot()),
        item.id.clone().filter(|id| !id.is_empty()),
    ) else {
        return;
    };
    let snapshot = item.clone();
    runtime().spawn(async move {
        cache::write_json(&scope, "details", &[&id], snapshot).await;
    });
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trickplay_key_and_user_data_lookup() {
        let item: BaseItemDto = serde_json::from_str(
            r#"{"Id":"m1","MediaSources":[{"Id":"s1"}],"Trickplay":{"s1":{"320":{"TileCount":2},"640":{"TileCount":4}}}}"#,
        )
        .unwrap();
        assert_eq!(
            trickplay_manifest_key(&item),
            Some(("m1".into(), "s1".into(), 320, 2))
        );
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
}
