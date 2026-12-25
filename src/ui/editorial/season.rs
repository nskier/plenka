use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;
use async_channel::bounded;

use super::media_page::{
    make_spec_strip, populate_spec_strip, wrap_details_column, HeroTitle, MediaPage,
};
use crate::api::models::BaseItemDto;
use crate::api::Api;
use crate::ui::media::fully_watched;
use crate::ui::runtime;
use crate::ui::virtual_list::{EpisodeListStyle, EpisodeListView};
use crate::ui::Navigate;

pub struct SeasonView {
    pub widget: gtk::Box,
    api: Api,
    page: MediaPage,
    breadcrumb: gtk::Button,
    breadcrumb_label: gtk::Label,
    series_target: Rc<RefCell<Option<(String, String)>>>,
    hero_title: HeroTitle,
    spec_strip: adw::WrapBox,
    episodes_summary: gtk::Label,
    episodes: EpisodeListView,
    spinner: gtk::Spinner,
    navigate: Rc<RefCell<Option<Navigate>>>,
}

impl SeasonView {
    pub fn new(api: Api) -> Self {
        crate::ui::style::ensure_registered();

        let crumb_icon = gtk::Image::from_icon_name("go-previous-symbolic");
        crumb_icon.set_pixel_size(14);
        let breadcrumb_label = gtk::Label::new(None);
        breadcrumb_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let crumb_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        crumb_box.append(&crumb_icon);
        crumb_box.append(&breadcrumb_label);
        let breadcrumb = gtk::Button::new();
        breadcrumb.set_child(Some(&crumb_box));
        breadcrumb.set_has_frame(false);
        breadcrumb.add_css_class("flat");
        breadcrumb.add_css_class("editorial-breadcrumb");
        breadcrumb.set_halign(gtk::Align::Start);
        breadcrumb.set_cursor_from_name(Some("pointer"));
        breadcrumb.set_visible(false);

        let hero_title = HeroTitle::new();

        let spinner = gtk::Spinner::new();
        spinner.set_halign(gtk::Align::Start);

        let hero = gtk::Box::new(gtk::Orientation::Vertical, 10);
        hero.set_hexpand(true);
        hero.append(&breadcrumb);
        hero.append(&hero_title.widget);
        hero.append(&spinner);

        let episodes = EpisodeListView::new(api.clone(), EpisodeListStyle::Editorial);

        let episodes_summary = gtk::Label::new(None);
        episodes_summary.set_xalign(1.0);
        episodes_summary.add_css_class("editorial-dim-text");
        episodes_summary.add_css_class("numeric");
        episodes_summary.set_visible(false);

        {
            let summary_weak = episodes_summary.downgrade();
            let read_summary = episodes.watched_summary_reader();
            episodes.set_on_watch_change(Some(Rc::new(move |_, _| {
                if let (Some(summary), Some((total, watched))) =
                    (summary_weak.upgrade(), read_summary())
                {
                    if total > 0 {
                        summary.set_text(&format!("{watched} of {total} watched"));
                        summary.set_visible(true);
                    }
                }
            })));
        }

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let page = MediaPage::new_with_virtual_list(&hero, &body, &episodes.grid);
        hero_title.bind_responsive(&page);
        page.connect_compact({
            let episodes = episodes.clone();
            move |is_compact| episodes.set_compact(is_compact)
        });
        page.connect_large_screen({
            let episodes = episodes.clone();
            move |large| episodes.set_two_columns(large)
        });

        let spec_strip = make_spec_strip(&page);
        body.append(&wrap_details_column(&spec_strip));

        let episodes_heading = gtk::Label::new(Some("EPISODES"));
        episodes_heading.set_xalign(0.0);
        episodes_heading.set_hexpand(true);
        episodes_heading.add_css_class("editorial-rail-label");

        let episodes_header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        episodes_header.append(&episodes_heading);
        episodes_header.append(&episodes_summary);

        let episodes_section_header = gtk::Box::new(gtk::Orientation::Vertical, 10);
        episodes_section_header.add_css_class("editorial-band");
        episodes_section_header.set_hexpand(true);
        episodes_section_header.set_margin_bottom(0);
        episodes_section_header.append(&episodes_header);
        body.append(&episodes_section_header);

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.set_vexpand(true);
        outer.append(&page.widget);

        let series_target: Rc<RefCell<Option<(String, String)>>> = Rc::new(RefCell::new(None));
        let navigate: Rc<RefCell<Option<Navigate>>> = Rc::new(RefCell::new(None));
        {
            let target = series_target.clone();
            let nav = navigate.clone();
            breadcrumb.connect_clicked(move |_| {
                let target = target.borrow().clone();
                let nav = nav.borrow().clone();
                if let (Some((id, name)), Some(nav)) = (target, nav) {
                    nav(id, name, "Series".to_string());
                }
            });
        }

        Self {
            widget: outer,
            api,
            page,
            breadcrumb,
            breadcrumb_label,
            series_target,
            hero_title,
            spec_strip,
            episodes_summary,
            episodes,
            spinner,
            navigate,
        }
    }

    pub fn set_open_item(&self, cb: Navigate) {
        self.episodes.set_open_item(Some(cb.clone()));
        *self.navigate.borrow_mut() = Some(cb);
    }

    pub fn page(&self) -> &MediaPage {
        &self.page
    }

    pub fn load(&self, season_id: &str, name: &str) {
        let load = self.page.begin(&self.api, season_id);
        self.hero_title.clear_logo();
        self.hero_title.set_text(name);
        self.breadcrumb.set_visible(false);
        *self.series_target.borrow_mut() = None;
        populate_spec_strip(&self.spec_strip, &[]);
        self.episodes_summary.set_text("");
        self.episodes_summary.set_visible(false);
        self.spinner.start();
        self.episodes.clear();

        let api = self.api.clone();
        let season_id = season_id.to_string();
        let (tx, rx) = bounded(1);
        runtime().spawn(async move {
            let result = async {
                let season = api.item(&season_id, crate::api::FIELD_DETAIL).await?;
                let series_id = season
                    .series_id
                    .clone()
                    .or_else(|| season.parent_id.clone())
                    .ok_or_else(|| anyhow::anyhow!("season is missing its series ID"))?;
                let (series, episodes) = tokio::try_join!(
                    api.item(&series_id, crate::api::FIELD_DETAIL),
                    api.episodes(&series_id, Some(&season_id)),
                )?;
                Ok::<_, anyhow::Error>((season, series, episodes))
            }
            .await;
            let _ = tx.send(result).await;
        });

        let api = self.api.clone();
        let hero_title = self.hero_title.clone();
        let breadcrumb = self.breadcrumb.clone();
        let breadcrumb_label = self.breadcrumb_label.clone();
        let series_target = self.series_target.clone();
        let spec_strip = self.spec_strip.clone();
        let episodes_summary = self.episodes_summary.clone();
        let episodes_list = self.episodes.clone();
        let spinner = self.spinner.clone();
        let page = self.page.clone();
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else {
                return;
            };
            if !load.is_current(&api) {
                return;
            }
            spinner.stop();
            let Ok((season, series, mut episodes)) = result else {
                return;
            };
            page.set_item(&api, &series);
            let series_name = series.name.as_deref().unwrap_or_default();
            if let Some(series_id) = series.id.as_deref().filter(|id| !id.is_empty()) {
                if !series_name.is_empty() {
                    breadcrumb_label.set_text(series_name);
                    breadcrumb.set_visible(true);
                    *series_target.borrow_mut() =
                        Some((series_id.to_string(), series_name.to_string()));
                }
            }
            let season_name = season
                .name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(series_name);
            hero_title.set_text(season_name);

            episodes.sort_by_key(|episode| episode.index_number.unwrap_or(0));
            let watched_count = episodes.iter().filter(|ep| fully_watched(ep)).count();
            let total = episodes.len();
            let mut specs: Vec<(String, String)> = Vec::new();
            if !series_name.is_empty() {
                specs.push(("SERIES".into(), series_name.to_string()));
            }
            if let Some(year) = season.production_year.or(series.production_year) {
                specs.push(("RELEASED".into(), year.to_string()));
            }
            specs.push(("EPISODES".into(), total.to_string()));
            if total > 0 {
                specs.push(("WATCHED".into(), format!("{watched_count} / {total}")));
                episodes_summary.set_text(&format!("{watched_count} of {total} watched"));
                episodes_summary.set_visible(true);
            }
            populate_spec_strip(&spec_strip, &specs);

            let arcs: Vec<Arc<BaseItemDto>> = episodes.into_iter().map(Arc::new).collect();
            episodes_list.set_episodes(&arcs, fully_watched);
        });
    }
}
