use adw::gtk;

use crate::api::Api;
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::{Navigate, Play};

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

pub async fn refresh_cached_series(api: &Api) {
    crate::ui::clean::series::refresh_cached_series(api).await;
}
