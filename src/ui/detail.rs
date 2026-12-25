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
        let cache_path = scope.path("details", &[&item_id], "json");
        runtime().block_on(cache::write_json(
            &scope,
            "details",
            &[&item_id],
            BaseItemDto {
                id: Some(item_id.clone()),
                name: Some("Warm".into()),
                type_field: Some("Movie".into()),
                ..Default::default()
            },
        ));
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
        let _ = std::fs::remove_file(cache_path);
    }
}
