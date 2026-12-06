use adw::gtk;

use crate::api::Api;
use crate::ui::editorial::media_page::MediaPage;
use crate::ui::{Navigate, Play};

pub const CONTINUE_SECTION: &str = crate::ui::clean::home::CONTINUE_SECTION;
pub const NEXT_SECTION: &str = crate::ui::clean::home::NEXT_SECTION;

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

    pub fn refresh(&self) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.refresh(),
            HomeViewInner::Editorial(view) => view.refresh(),
        }
    }

    pub fn clear(&self) {
        match &self.inner {
            HomeViewInner::Clean(view) => view.clear(),
            HomeViewInner::Editorial(view) => view.clear(),
        }
    }
}
