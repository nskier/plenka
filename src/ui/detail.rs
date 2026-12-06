use adw::gtk;

use crate::api::Api;
use crate::playback::PlaybackManager;
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::{Navigate, Play};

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
}

pub async fn refresh_cached_details(api: &Api) {
    crate::ui::clean::detail::refresh_cached_details(api).await;
}
