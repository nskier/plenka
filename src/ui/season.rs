use adw::gtk;

use crate::api::Api;
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::Navigate;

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
}
