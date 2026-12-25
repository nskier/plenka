use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock};

use adw::{gio, glib, gtk, gtk::prelude::*};
use async_channel::bounded;
use gtk::subclass::prelude::*;

use crate::api::{models::BaseItemDto, Api};
use crate::ui::async_image::AsyncImage;
use crate::ui::media::{fully_watched, rounded_image_frame, WatchedIndicator};
use crate::ui::style::set_css_class;
use crate::ui::{card, runtime, Navigate};

pub(crate) type WatchChangeCallback = Rc<dyn Fn(String, bool)>;
type WatchChangeSlot = Rc<RefCell<Option<WatchChangeCallback>>>;
pub(crate) type CellMap<C> = Rc<RefCell<HashMap<usize, C>>>;

/// Build a virtualized `gtk::GridView` backed by a `gio::ListStore` of `BoxedAnyObject`,
/// tracking live cells in a plain-Rust map without custom GObject cell subclasses.
pub(crate) fn make_virtual_grid<Item: 'static, C: 'static>(
    setup: impl Fn() -> (gtk::Widget, C) + 'static,
    bind: impl Fn(&C, &Item) + 'static,
    unbind: impl Fn(&C) + 'static,
) -> (gtk::GridView, gio::ListStore, CellMap<C>) {
    crate::ui::style::ensure_registered();
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let cells: CellMap<C> = Default::default();
    let unbind = Rc::new(unbind);
    let factory = gtk::SignalListItemFactory::new();

    let (c_setup, c_bind, c_unbind, c_teardown) =
        (cells.clone(), cells.clone(), cells.clone(), cells.clone());
    factory.connect_setup(move |_, obj| {
        let Some(li) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        li.set_activatable(false);
        li.set_selectable(false);
        let (root, cell) = setup();
        li.set_child(Some(&root));
        c_setup.borrow_mut().insert(li.as_ptr() as usize, cell);
    });
    factory.connect_bind(move |_, obj| {
        let Some(li) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(boxed) = li
            .item()
            .and_then(|o| o.downcast::<glib::BoxedAnyObject>().ok())
        else {
            return;
        };
        if let Some(cell) = c_bind.borrow().get(&(li.as_ptr() as usize)) {
            bind(cell, &boxed.borrow::<Item>());
        }
    });
    let unbind_cb = unbind.clone();
    factory.connect_unbind(move |_, obj| {
        if let Some(li) = obj.downcast_ref::<gtk::ListItem>() {
            if let Some(cell) = c_unbind.borrow().get(&(li.as_ptr() as usize)) {
                unbind_cb(cell);
            }
        }
    });
    factory.connect_teardown(move |_, obj| {
        if let Some(li) = obj.downcast_ref::<gtk::ListItem>() {
            if let Some(cell) = c_teardown.borrow_mut().remove(&(li.as_ptr() as usize)) {
                unbind(&cell);
            }
            li.set_child(gtk::Widget::NONE);
        }
    });

    let grid = gtk::GridView::new(
        Some(gtk::NoSelection::new(Some(store.clone()))),
        Some(factory),
    );
    grid.set_min_columns(1);
    grid.set_single_click_activate(false);
    grid.set_enable_rubberband(false);
    grid.set_hscroll_policy(gtk::ScrollablePolicy::Minimum);
    (grid, store, cells)
}

mod header_list_imp {
    use super::*;

    #[derive(Default)]
    pub struct HeaderListScrollable {
        pub(super) header: OnceCell<gtk::Widget>,
        pub(super) list: OnceCell<gtk::Widget>,
        pub(super) inner_vadj: OnceCell<gtk::Adjustment>,
        pub(super) hadj: RefCell<Option<gtk::Adjustment>>,
        pub(super) vadj: RefCell<Option<gtk::Adjustment>>,
        pub(super) vadj_sig: RefCell<Option<glib::SignalHandlerId>>,
        pub(super) hpolicy: Cell<Option<gtk::ScrollablePolicy>>,
        pub(super) vpolicy: Cell<Option<gtk::ScrollablePolicy>>,
        pub(super) bottom_margin: Cell<i32>,
        pub(super) bottom_anchor: Cell<bool>,
        pub(super) in_allocate: Cell<bool>,
        pub(super) clip_state: Cell<(i32, f64, f64)>, // (header_h, list_h, scroll_y)
    }

    #[glib::object_subclass]
    impl ObjectSubclass for HeaderListScrollable {
        const NAME: &'static str = "PlenkaHeaderListScrollable";
        type Type = super::HeaderListScrollable;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable,);
    }

    impl ObjectImpl for HeaderListScrollable {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPS.get_or_init(|| {
                [
                    "hadjustment",
                    "vadjustment",
                    "hscroll-policy",
                    "vscroll-policy",
                ]
                .into_iter()
                .map(glib::ParamSpecOverride::for_interface::<gtk::Scrollable>)
                .collect()
            })
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            match pspec.name() {
                "hadjustment" => {
                    *self.hadj.borrow_mut() = value.get().ok().flatten();
                    self.obj().queue_allocate();
                }
                "vadjustment" => {
                    if let (Some(old), Some(sig)) = (
                        self.vadj.borrow_mut().take(),
                        self.vadj_sig.borrow_mut().take(),
                    ) {
                        old.disconnect(sig);
                    }
                    let adj: Option<gtk::Adjustment> = value.get().ok().flatten();
                    if let Some(ref adj) = adj {
                        let weak = self.obj().downgrade();
                        let sig = adj.connect_value_changed(move |_| {
                            if let Some(w) = weak.upgrade().filter(|w| !w.imp().in_allocate.get()) {
                                w.queue_allocate();
                            }
                        });
                        *self.vadj_sig.borrow_mut() = Some(sig);
                    }
                    *self.vadj.borrow_mut() = adj;
                    self.obj().queue_allocate();
                }
                "hscroll-policy" => {
                    self.hpolicy.set(value.get().ok());
                    self.obj().queue_resize();
                }
                "vscroll-policy" => {
                    self.vpolicy.set(value.get().ok());
                    self.obj().queue_resize();
                }
                _ => {}
            }
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            let def = gtk::ScrollablePolicy::Minimum;
            match pspec.name() {
                "hadjustment" => self.hadj.borrow().to_value(),
                "vadjustment" => self.vadj.borrow().to_value(),
                "hscroll-policy" => self.hpolicy.get().unwrap_or(def).to_value(),
                "vscroll-policy" => self.vpolicy.get().unwrap_or(def).to_value(),
                name => unimplemented!("unknown property {name}"),
            }
        }

        fn dispose(&self) {
            if let (Some(old), Some(sig)) = (
                self.vadj.borrow_mut().take(),
                self.vadj_sig.borrow_mut().take(),
            ) {
                old.disconnect(sig);
            }
            for child in [self.header.get(), self.list.get()].into_iter().flatten() {
                if child.parent().is_some() {
                    child.unparent();
                }
            }
        }
    }

    impl WidgetImpl for HeaderListScrollable {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            if orientation == gtk::Orientation::Horizontal {
                let nat_w = self
                    .header
                    .get()
                    .filter(|h| h.should_layout())
                    .map(|h| h.measure(gtk::Orientation::Horizontal, -1).1.max(0))
                    .unwrap_or(0);
                (0, nat_w, -1, -1)
            } else {
                (0, 0, -1, -1)
            }
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let (Some(header), Some(list), Some(iv)) =
                (self.header.get(), self.list.get(), self.inner_vadj.get())
            else {
                return;
            };
            if width <= 0 || height <= 0 {
                return;
            }
            self.in_allocate.set(true);

            let (w, h) = (width as f64, height as f64);
            if let Some(hadj) = self.hadj.borrow().as_ref() {
                hadj.configure(0.0, 0.0, w, (w * 0.1).max(1.0), w * 0.9, w);
            }

            let (ms, me, mb) = (
                header.margin_start(),
                header.margin_end(),
                self.bottom_margin.get(),
            );
            let list_w = (width - ms - me).max(1);
            let measure_v = |w: &gtk::Widget, for_w: i32| {
                let (min_h, nat_h, _, _) = w.measure(gtk::Orientation::Vertical, for_w);
                min_h.max(nat_h).max(0)
            };
            let header_vis = header.should_layout();
            let header_nat = if header_vis {
                measure_v(header, width)
            } else {
                0
            };
            let list_vis = list.should_layout();
            let measured_list = if list_vis {
                measure_v(list, list_w) as f64
            } else {
                0.0
            };
            let header_h = if self.bottom_anchor.get() && header_vis {
                (h - mb as f64 - measured_list)
                    .round()
                    .max(header_nat as f64) as i32
            } else {
                header_nat
            };

            let list_top = header_h as f64;
            let max_scroll = (list_top + measured_list + mb as f64 - h).max(0.0);
            let scroll_y = self
                .vadj
                .borrow()
                .as_ref()
                .map(|a| a.value().clamp(0.0, max_scroll))
                .unwrap_or(0.0);
            let shift = |x: f32, y: f32| {
                Some(gtk::gsk::Transform::new().translate(&gtk::graphene::Point::new(x, y)))
            };

            if header_vis {
                header.allocate(width, header_h.max(1), -1, shift(0.0, -scroll_y as f32));
            }

            let mut list_h = measured_list;
            if list_vis {
                let screen_y = (list_top - scroll_y).max(0.0);
                let (alloc_h, y_pos, inner_scroll) = if measured_list <= 0.0 {
                    (0, list_top - scroll_y, 0.0)
                } else if screen_y < h {
                    let is = (scroll_y - list_top).max(0.0);
                    let ah = (h - screen_y)
                        .min((measured_list - is).max(1.0))
                        .round()
                        .max(1.0) as i32;
                    (ah, screen_y, is)
                } else {
                    (1, h, 0.0)
                };
                iv.set_value(inner_scroll.min((measured_list - alloc_h as f64).max(0.0)));
                list.allocate(list_w, alloc_h, -1, shift(ms as f32, y_pos as f32));
                if measured_list > 0.0 && iv.upper() > alloc_h as f64 {
                    list_h = iv.upper();
                    let target = inner_scroll.min((list_h - alloc_h as f64).max(0.0));
                    if alloc_h > 1 && (iv.value() - target).abs() > 0.5 {
                        iv.set_value(target);
                        list.allocate(list_w, alloc_h, -1, shift(ms as f32, y_pos as f32));
                    }
                }
            }

            let total_h = (list_top + list_h + mb as f64).max(h);
            let final_scroll = scroll_y.min((total_h - h).max(0.0));
            if let Some(v) = self.vadj.borrow().as_ref() {
                v.configure(final_scroll, 0.0, total_h, (h * 0.1).max(20.0), h * 0.9, h);
            }
            self.clip_state.set((header_h, list_h, final_scroll));
            self.in_allocate.set(false);
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let (obj, (header_h, list_h, scroll_y)) = (self.obj(), self.clip_state.get());
            if let Some(h) = self
                .header
                .get()
                .filter(|h| h.should_layout() && header_h as f64 > scroll_y)
            {
                obj.snapshot_child(h, snapshot);
            }
            if let Some(l) = self.list.get().filter(|l| {
                l.should_layout()
                    && list_h > 0.0
                    && header_h as f64 - scroll_y < obj.height() as f64
            }) {
                obj.snapshot_child(l, snapshot);
            }
        }
    }

    impl ScrollableImpl for HeaderListScrollable {}
}

glib::wrapper! {
    /// Scrollable container placing a header above a virtualized `GridView` / `ListView`
    /// inside a single `gtk::ScrolledWindow`.
    pub struct HeaderListScrollable(ObjectSubclass<header_list_imp::HeaderListScrollable>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

impl HeaderListScrollable {
    pub fn new(
        header: &impl IsA<gtk::Widget>,
        list: &(impl IsA<gtk::Widget> + IsA<gtk::Scrollable>),
    ) -> Self {
        let w: Self = glib::Object::new();
        w.set_overflow(gtk::Overflow::Hidden);
        w.set_hexpand(true);
        w.set_vexpand(true);

        let inner_vadj = gtk::Adjustment::new(0.0, 0.0, 0.0, 10.0, 100.0, 0.0);
        list.set_vadjustment(Some(&inner_vadj));

        let (hw, lw) = (
            header.upcast_ref::<gtk::Widget>(),
            list.upcast_ref::<gtk::Widget>(),
        );
        hw.set_parent(&w);
        lw.set_parent(&w);
        let imp = w.imp();
        let _ = imp.header.set(hw.clone());
        let _ = imp.list.set(lw.clone());
        let _ = imp.inner_vadj.set(inner_vadj.clone());

        let weak = w.downgrade();
        inner_vadj.connect_upper_notify(move |_| {
            if let Some(w) = weak.upgrade().filter(|w| !w.imp().in_allocate.get()) {
                w.queue_allocate();
            }
        });
        let weak = w.downgrade();
        inner_vadj.connect_value_changed(move |iv| {
            let Some(w) = weak.upgrade().filter(|w| !w.imp().in_allocate.get()) else {
                return;
            };
            let imp = w.imp();
            let Some(outer) = imp.vadj.borrow().clone() else {
                return;
            };
            let (header_h, _, _) = imp.clip_state.get();
            let max_val = (outer.upper() - outer.page_size()).max(outer.lower());
            let target = (header_h as f64 + iv.value()).clamp(outer.lower(), max_val);
            if (outer.value() - target).abs() > 0.5 {
                outer.set_value(target);
            }
        });
        w
    }

    pub fn set_bottom_margin(&self, bottom: i32) {
        self.imp().bottom_margin.set(bottom.max(0));
        self.queue_resize();
    }

    pub fn set_bottom_anchor(&self, enabled: bool) {
        if self.imp().bottom_anchor.replace(enabled) != enabled {
            self.queue_allocate();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EpisodeListStyle {
    Clean,
    Editorial,
}

impl EpisodeListStyle {
    fn image_height(self) -> i32 {
        match self {
            Self::Clean => 112,
            Self::Editorial => 108,
        }
    }
}

pub(crate) struct EpisodeItem {
    episode: Arc<BaseItemDto>,
    watched: Cell<bool>,
    busy: Cell<bool>,
    error_tooltip: Cell<Option<&'static str>>,
    bound_cell: RefCell<Option<Weak<EpisodeRowWidgets>>>,
}

impl EpisodeItem {
    pub(crate) fn new(episode: Arc<BaseItemDto>, watched: bool) -> Rc<Self> {
        Rc::new(Self {
            episode,
            watched: Cell::new(watched),
            busy: Cell::new(false),
            error_tooltip: Cell::new(None),
            bound_cell: RefCell::new(None),
        })
    }

    fn id(&self) -> Option<&str> {
        self.episode.id.as_deref().filter(|id| !id.is_empty())
    }

    fn notify_bound(&self) {
        if let Some(cell) = self.bound_cell.borrow().as_ref().and_then(Weak::upgrade) {
            cell.sync_item_state(self);
        }
    }

    fn toggle_watched(self: &Rc<Self>, api: &Api, on_watch_change: Option<WatchChangeCallback>) {
        if self.busy.get() {
            return;
        }
        let Some(id) = self.id().map(str::to_string) else {
            return;
        };
        let (next, gen) = (!self.watched.get(), api.generation());
        self.watched.set(next);
        self.error_tooltip.set(None);
        self.busy.set(true);
        self.notify_bound();
        if let Some(cb) = &on_watch_change {
            cb(id.clone(), next);
        }
        api.emit_local_content_changed();

        let (tx, rx) = bounded(1);
        let (api_task, id_task) = (api.clone(), id.clone());
        runtime().spawn(async move {
            let res = if api_task.generation() != gen {
                Err(anyhow::anyhow!("session changed"))
            } else {
                api_task.mark_watched(&id_task, next).await
            };
            let _ = tx.send(res).await;
        });

        let (api_main, item) = (api.clone(), Rc::clone(self));
        glib::spawn_future_local(async move {
            let res = rx.recv().await;
            item.busy.set(false);
            if api_main.generation() == gen && matches!(res, Ok(Err(_))) {
                item.watched.set(!next);
                item.error_tooltip
                    .set(Some("Could not update watched state"));
                if let Some(cb) = on_watch_change {
                    cb(id, !next);
                }
            }
            item.notify_bound();
        });
    }
}

pub(crate) struct EpisodeRowWidgets {
    pub(crate) root: gtk::Box,
    style: EpisodeListStyle,
    image: AsyncImage,
    image_frame: gtk::Overlay,
    indicator: WatchedIndicator,
    progress: gtk::ProgressBar,
    kicker: gtk::Label,
    sep: gtk::Label,
    detail: gtk::Label,
    title: gtk::Label,
    overview: gtk::Label,
    watched_button: gtk::Button,
    bound_item: Rc<RefCell<Option<Rc<EpisodeItem>>>>,
}

impl EpisodeRowWidgets {
    pub(crate) fn new(
        api: Api,
        style: EpisodeListStyle,
        (tw, th): (i32, i32),
        navigate: Rc<RefCell<Option<Navigate>>>,
        on_watch_change: WatchChangeSlot,
    ) -> Rc<Self> {
        crate::ui::style::ensure_registered();

        let image = AsyncImage::new();
        image.picture.set_hexpand(false);
        image.picture.set_vexpand(false);
        let image_frame = rounded_image_frame(&image.picture, tw, th);
        image_frame.set_hexpand(false);
        image_frame.set_vexpand(false);

        let indicator = WatchedIndicator::add_to(&image_frame, false);
        let progress = gtk::ProgressBar::new();
        progress.set_hexpand(true);
        progress.set_halign(gtk::Align::Fill);
        progress.set_valign(gtk::Align::End);
        progress.set_can_target(false);
        progress.set_visible(false);
        progress.add_css_class("media-card-progress");
        image_frame.add_overlay(&progress);
        image_frame.set_measure_overlay(&progress, false);
        image_frame.set_clip_overlay(&progress, true);

        let clean = style == EpisodeListStyle::Clean;
        let meta_cls = if clean {
            "dim-label"
        } else {
            "episode-row-meta"
        };
        let label = |text: Option<&str>, classes: &[&str]| {
            let l = gtk::Label::new(text);
            l.set_xalign(0.0);
            for cls in classes {
                l.add_css_class(cls);
            }
            l
        };
        let kicker = label(None, &["episode-row-kicker", "numeric"]);
        let sep = label(Some("·"), &[meta_cls]);
        let detail = label(None, &[meta_cls, "numeric"]);
        let meta_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        meta_row.append(&kicker);
        meta_row.append(&sep);
        meta_row.append(&detail);

        let title = label(None, &["episode-row-title"]);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_max_width_chars(1);

        let overview = label(
            None,
            if clean {
                &["dim-label", "series-episode-overview"]
            } else {
                &["series-episode-overview"]
            },
        );
        overview.set_wrap(true);
        overview.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        overview.set_ellipsize(gtk::pango::EllipsizeMode::End);
        overview.set_lines(2);
        overview.set_max_width_chars(1);
        overview.set_visible(false);

        let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        text.append(&meta_row);
        text.append(&title);
        text.append(&overview);

        let content = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        content.append(&image_frame);
        content.append(&text);

        let bound_item: Rc<RefCell<Option<Rc<EpisodeItem>>>> = Default::default();
        let button = gtk::Button::new();
        button.set_child(Some(&content));
        button.set_has_frame(false);
        button.set_hexpand(true);
        button.set_halign(gtk::Align::Fill);
        button.add_css_class("flat");
        button.add_css_class("episode-row-button");
        button.set_cursor_from_name(Some("pointer"));
        let b_nav = bound_item.clone();
        button.connect_clicked(move |_| {
            if let (Some(nav), Some(item)) = (navigate.borrow().clone(), b_nav.borrow().clone()) {
                nav(
                    item.episode.id.clone().unwrap_or_default(),
                    item.episode.name.clone().unwrap_or_default(),
                    "Episode".into(),
                );
            }
        });

        let watched_button = gtk::Button::new();
        watched_button.set_margin_end(10);
        watched_button.set_valign(gtk::Align::Center);
        for cls in ["circular", "flat", "episode-row-watched"] {
            watched_button.add_css_class(cls);
        }
        let b_watch = bound_item.clone();
        watched_button.connect_clicked(move |_| {
            if let Some(item) = b_watch.borrow().clone() {
                item.toggle_watched(&api, on_watch_change.borrow().clone());
            }
        });

        let root = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        root.add_css_class("episode-row");
        root.append(&button);
        root.append(&watched_button);

        Rc::new(Self {
            root,
            style,
            image,
            image_frame,
            indicator,
            progress,
            kicker,
            sep,
            detail,
            title,
            overview,
            watched_button,
            bound_item,
        })
    }

    pub(crate) fn bind(self: &Rc<Self>, api: &Api, item: &Rc<EpisodeItem>, (w, h): (i32, i32)) {
        self.unbind();
        *self.bound_item.borrow_mut() = Some(Rc::clone(item));
        *item.bound_cell.borrow_mut() = Some(Rc::downgrade(self));
        self.image_frame.set_size_request(w, h);

        let ep = &item.episode;
        let kicker = ep
            .index_number
            .map(|n| format!("EPISODE {n}"))
            .unwrap_or_else(|| card::episode_label(ep));
        let mut parts = Vec::new();
        if let Some(d) = ep.run_time_ticks {
            parts.push(crate::ui::format_duration(Some(d)));
        }
        if let Some(r) = ep.community_rating {
            parts.push(format!("★ {r:.1}"));
        }
        let detail = parts.join("  ·  ");
        self.kicker.set_text(&kicker);
        self.kicker.set_visible(!kicker.is_empty());
        self.sep
            .set_visible(!kicker.is_empty() && !detail.is_empty());
        self.detail.set_text(&detail);
        self.detail.set_visible(!detail.is_empty());
        self.title.set_text(ep.name.as_deref().unwrap_or("Episode"));

        let overview = ep
            .overview
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        self.overview.set_text(&overview);
        self.overview.set_visible(!overview.is_empty());

        self.sync_item_state(item);
        self.image.clear();
        self.image.load_item_image(
            api,
            ep.id.as_deref().unwrap_or_default(),
            "Primary",
            ep.image_tag("Primary"),
            360,
        );
    }

    pub(crate) fn unbind(&self) {
        if let Some(prev) = self.bound_item.borrow_mut().take() {
            *prev.bound_cell.borrow_mut() = None;
        }
        self.image.clear();
        self.indicator.set_watched(false);
        self.progress.set_visible(false);
    }

    fn sync_item_state(&self, item: &EpisodeItem) {
        let watched = item.watched.get();
        self.indicator.set_watched(watched);
        let pct = (!watched)
            .then(|| item.episode.user_data.as_ref()?.played_percentage)
            .flatten()
            .filter(|p| *p > 0.0);
        self.progress.set_visible(pct.is_some());
        if let Some(p) = pct {
            self.progress.set_fraction((p / 100.0).clamp(0.0, 1.0));
        }
        let has_id = item.id().is_some();
        self.watched_button.set_visible(has_id);
        if !has_id {
            return;
        }
        self.watched_button.set_sensitive(!item.busy.get());
        self.watched_button.set_icon_name(if watched {
            "view-conceal-symbolic"
        } else {
            "view-reveal-symbolic"
        });
        let cls = if self.style == EpisodeListStyle::Clean {
            "media-watched-active"
        } else {
            "editorial-watched-active"
        };
        set_css_class(&self.watched_button, cls, watched);
        self.watched_button
            .set_tooltip_text(Some(item.error_tooltip.get().unwrap_or(if watched {
                "Mark as unwatched"
            } else {
                "Mark as watched"
            })));
    }

    #[cfg(test)]
    pub(crate) fn thumbnail_widgets(&self) -> (gtk::Overlay, gtk::Picture) {
        (self.image_frame.clone(), self.image.picture.clone())
    }
}

#[derive(Clone)]
pub(crate) struct EpisodeListView {
    pub grid: gtk::GridView,
    store: gio::ListStore,
    cells: CellMap<Rc<EpisodeRowWidgets>>,
    style: EpisodeListStyle,
    compact: Rc<Cell<bool>>,
    thumb_dims: Rc<Cell<(i32, i32, i32, i32)>>,
    navigate: Rc<RefCell<Option<Navigate>>>,
    on_watch_change: WatchChangeSlot,
}

impl EpisodeListView {
    pub(crate) fn new(api: Api, style: EpisodeListStyle) -> Self {
        let compact = Rc::new(Cell::new(false));
        let full_w = (style.image_height() as f64 * (16.0 / 9.0)).round() as i32;
        let thumb_dims = Rc::new(Cell::new(thumb_sizes(full_w, 16.0 / 9.0)));
        let navigate: Rc<RefCell<Option<Navigate>>> = Default::default();
        let on_watch_change: WatchChangeSlot = Default::default();

        let current_size = |c: &Cell<bool>, d: &Cell<(i32, i32, i32, i32)>| {
            let (fw, fh, cw, ch) = d.get();
            if c.get() {
                (cw, ch)
            } else {
                (fw, fh)
            }
        };
        let (grid, store, cells) = make_virtual_grid::<Rc<EpisodeItem>, Rc<EpisodeRowWidgets>>(
            {
                let (api, c, d, nav, owc) = (
                    api.clone(),
                    compact.clone(),
                    thumb_dims.clone(),
                    navigate.clone(),
                    on_watch_change.clone(),
                );
                move || {
                    let cell = EpisodeRowWidgets::new(
                        api.clone(),
                        style,
                        current_size(&c, &d),
                        nav.clone(),
                        owc.clone(),
                    );
                    (cell.root.clone().upcast(), cell)
                }
            },
            {
                let (c, d) = (compact.clone(), thumb_dims.clone());
                move |cell, item| cell.bind(&api, item, current_size(&c, &d))
            },
            |cell| cell.unbind(),
        );
        grid.set_max_columns(if style == EpisodeListStyle::Editorial {
            2
        } else {
            1
        });
        grid.set_halign(gtk::Align::Fill);
        grid.set_valign(gtk::Align::Start);
        grid.add_css_class("episode-list");
        set_css_class(&grid, "two-columns", style == EpisodeListStyle::Editorial);

        Self {
            grid,
            store,
            cells,
            style,
            compact,
            thumb_dims,
            navigate,
            on_watch_change,
        }
    }

    fn apply_thumb_size(&self) {
        let (fw, fh, cw, ch) = self.thumb_dims.get();
        let (w, h) = if self.compact.get() {
            (cw, ch)
        } else {
            (fw, fh)
        };
        for cell in self.cells.borrow().values() {
            cell.image_frame.set_size_request(w, h);
        }
    }

    pub(crate) fn set_compact(&self, compact: bool) {
        self.compact.set(compact);
        self.apply_thumb_size();
    }

    pub(crate) fn set_open_item(&self, cb: Option<Navigate>) {
        *self.navigate.borrow_mut() = cb;
    }

    pub(crate) fn set_on_watch_change(&self, cb: Option<WatchChangeCallback>) {
        *self.on_watch_change.borrow_mut() = cb;
    }

    pub(crate) fn set_two_columns(&self, two_columns: bool) {
        self.grid.set_max_columns(if two_columns { 2 } else { 1 });
        set_css_class(&self.grid, "two-columns", two_columns);
    }

    pub(crate) fn clear(&self) {
        self.store.remove_all();
    }

    pub(crate) fn set_episodes(
        &self,
        episodes: &[Arc<BaseItemDto>],
        watched_lookup: impl Fn(&BaseItemDto) -> bool,
    ) {
        let ratio = episodes
            .iter()
            .filter_map(|e| e.primary_image_aspect_ratio)
            .filter(|r| *r > 0.0)
            .min_by(f64::total_cmp)
            .unwrap_or(16.0 / 9.0);
        let width = (self.style.image_height() as f64 * ratio).round() as i32;
        self.thumb_dims.set(thumb_sizes(width, ratio as f32));
        self.apply_thumb_size();
        let objects: Vec<_> = episodes
            .iter()
            .map(|ep| {
                glib::BoxedAnyObject::new(EpisodeItem::new(Arc::clone(ep), watched_lookup(ep)))
            })
            .collect();
        self.store.splice(0, self.store.n_items(), &objects);
    }

    fn iter_items(&self) -> impl Iterator<Item = Rc<EpisodeItem>> + '_ {
        (0..self.store.n_items()).filter_map(|i| {
            self.store
                .item(i)
                .and_then(|o| o.downcast::<glib::BoxedAnyObject>().ok())
                .map(|b| Rc::clone(&b.borrow::<Rc<EpisodeItem>>()))
        })
    }

    pub(crate) fn sync_watched(&self, watched_for_id: impl Fn(&str) -> Option<bool>) {
        for item in self.iter_items() {
            if let Some(w) = item.id().and_then(&watched_for_id) {
                if item.watched.replace(w) != w {
                    item.error_tooltip.set(None);
                    item.notify_bound();
                }
            }
        }
    }

    pub(crate) fn watched_summary(&self) -> (usize, usize) {
        store_watched_summary(&self.store)
    }

    pub(crate) fn watched_summary_reader(&self) -> impl Fn() -> Option<(usize, usize)> + 'static {
        let store = self.store.downgrade();
        move || store.upgrade().map(|s| store_watched_summary(&s))
    }
}

fn store_watched_summary(store: &gio::ListStore) -> (usize, usize) {
    let total = store.n_items() as usize;
    let watched = (0..store.n_items())
        .filter_map(|i| {
            store
                .item(i)
                .and_then(|o| o.downcast::<glib::BoxedAnyObject>().ok())
                .map(|b| b.borrow::<Rc<EpisodeItem>>().watched.get())
        })
        .filter(|&w| w)
        .count();
    (total, watched)
}

fn thumb_sizes(full_width: i32, ratio: f32) -> (i32, i32, i32, i32) {
    let r = if ratio.is_finite() && ratio > 0.0 {
        ratio
    } else {
        16.0 / 9.0
    };
    let fw = full_width.max(1);
    (
        fw,
        (fw as f32 / r).round().max(1.0) as i32,
        112,
        (112.0 / r).round().max(1.0) as i32,
    )
}

#[derive(Clone, Debug)]
struct SeasonStats {
    total: usize,
    watched: usize,
    child_count: Option<i64>,
    fallback_watched: bool,
}

impl SeasonStats {
    fn is_fully_watched(&self) -> bool {
        let complete = self.watched == self.total;
        if self.total == 0 || self.child_count.is_some_and(|c| c > self.total as i64) {
            self.fallback_watched && complete
        } else {
            complete
        }
    }
}

/// Pre-sorted, O(1)-indexed episode/season watched state for SeriesView.
#[derive(Default)]
pub(crate) struct SeriesEpisodeIndex {
    episodes: Vec<Arc<BaseItemDto>>,
    watched: Vec<bool>,
    index_by_id: HashMap<String, usize>,
    by_season: HashMap<String, Vec<Arc<BaseItemDto>>>,
    season_stats: HashMap<String, SeasonStats>,
    total_watched: usize,
}

impl SeriesEpisodeIndex {
    pub(crate) fn from_loaded(
        seasons: &[BaseItemDto],
        episodes_by_season: HashMap<String, Vec<BaseItemDto>>,
    ) -> Self {
        let mut by_season = HashMap::with_capacity(episodes_by_season.len().max(seasons.len()));
        let mut episodes = Vec::with_capacity(episodes_by_season.values().map(Vec::len).sum());
        for (season_id, eps) in episodes_by_season {
            let mut arcs: Vec<_> = eps.into_iter().map(Arc::new).collect();
            arcs.sort_by_key(|ep| ep.index_number.unwrap_or(0));
            episodes.extend(arcs.iter().cloned());
            by_season.insert(season_id, arcs);
        }
        let mut season_stats = HashMap::with_capacity(seasons.len());
        for s in seasons {
            let Some(id) = s.id.as_ref().filter(|id| !id.is_empty()).cloned() else {
                continue;
            };
            by_season.entry(id.clone()).or_default();
            season_stats.insert(
                id,
                SeasonStats {
                    total: 0,
                    watched: 0,
                    child_count: s.child_count,
                    fallback_watched: fully_watched(s),
                },
            );
        }

        episodes.sort_by_key(|e| {
            (
                e.parent_index_number.unwrap_or(0),
                e.index_number.unwrap_or(0),
            )
        });
        let mut watched = Vec::with_capacity(episodes.len());
        let mut index_by_id = HashMap::with_capacity(episodes.len());
        let mut total_watched = 0;
        for (idx, ep) in episodes.iter().enumerate() {
            let w = fully_watched(ep);
            watched.push(w);
            total_watched += usize::from(w);
            if let Some(id) = ep.id.as_deref().filter(|id| !id.is_empty()) {
                index_by_id.insert(id.to_string(), idx);
            }
            if let Some(s) = ep
                .season_id
                .as_deref()
                .or(ep.parent_id.as_deref())
                .and_then(|k| season_stats.get_mut(k))
            {
                s.total += 1;
                s.watched += usize::from(w);
            }
        }
        Self {
            episodes,
            watched,
            index_by_id,
            by_season,
            season_stats,
            total_watched,
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
    pub(crate) fn len(&self) -> usize {
        self.episodes.len()
    }
    pub(crate) fn total_watched(&self) -> usize {
        self.total_watched
    }
    pub(crate) fn all_watched(&self) -> bool {
        !self.episodes.is_empty() && self.total_watched == self.episodes.len()
    }
    pub(crate) fn season_episodes(&self, id: &str) -> &[Arc<BaseItemDto>] {
        self.by_season.get(id).map_or(&[], Vec::as_slice)
    }
    pub(crate) fn is_episode_watched(&self, id: &str) -> Option<bool> {
        self.index_by_id.get(id).map(|&i| self.watched[i])
    }
    pub(crate) fn is_watched(&self, ep: &BaseItemDto) -> bool {
        ep.id
            .as_deref()
            .and_then(|id| self.is_episode_watched(id))
            .unwrap_or_else(|| fully_watched(ep))
    }
    pub(crate) fn season_is_fully_watched(&self, id: &str) -> Option<bool> {
        self.season_stats.get(id).map(SeasonStats::is_fully_watched)
    }
    pub(crate) fn all_season_watched_states(&self) -> Vec<(String, bool)> {
        self.season_stats
            .iter()
            .map(|(id, s)| (id.clone(), s.is_fully_watched()))
            .collect()
    }
    pub(crate) fn season_watched_summary(&self, id: &str) -> Option<(usize, usize)> {
        self.season_stats
            .get(id)
            .filter(|s| s.total > 0)
            .map(|s| (s.total, s.watched))
    }

    pub(crate) fn set_watched(
        &mut self,
        episode_id: &str,
        watched: bool,
    ) -> Option<(String, bool)> {
        let &idx = self.index_by_id.get(episode_id)?;
        if self.watched[idx] == watched {
            return None;
        }
        let delta = if watched { 1isize } else { -1 };
        self.watched[idx] = watched;
        self.total_watched = self.total_watched.saturating_add_signed(delta);
        let key = self.episodes[idx]
            .season_id
            .as_deref()
            .or(self.episodes[idx].parent_id.as_deref())?
            .to_string();
        let s = self.season_stats.get_mut(&key)?;
        s.watched = s.watched.saturating_add_signed(delta);
        Some((key, s.is_fully_watched()))
    }

    pub(crate) fn next_unwatched_or_first(&self) -> Option<(&BaseItemDto, bool)> {
        self.watched
            .iter()
            .position(|&w| !w)
            .map(|i| (self.episodes[i].as_ref(), false))
            .or_else(|| self.episodes.first().map(|ep| (ep.as_ref(), true)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::UserDataDto;

    fn ep(id: &str, s: &str, sn: i64, en: i64, played: bool) -> BaseItemDto {
        BaseItemDto {
            id: Some(id.into()),
            name: Some(format!("Episode {en}")),
            type_field: Some("Episode".into()),
            parent_id: Some(s.into()),
            season_id: Some(s.into()),
            parent_index_number: Some(sn),
            index_number: Some(en),
            user_data: Some(UserDataDto {
                played: Some(played),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn series_episode_index_tracks_watched_counts_and_next_unwatched() {
        let seasons: Vec<_> = ["s1", "s2"]
            .into_iter()
            .map(|id| BaseItemDto {
                id: Some(id.into()),
                type_field: Some("Season".into()),
                child_count: Some(2),
                ..Default::default()
            })
            .collect();
        let mut idx = SeriesEpisodeIndex::from_loaded(
            &seasons,
            HashMap::from([
                (
                    "s2".into(),
                    vec![ep("s2e2", "s2", 2, 2, false), ep("s2e1", "s2", 2, 1, false)],
                ),
                (
                    "s1".into(),
                    vec![ep("s1e2", "s1", 1, 2, false), ep("s1e1", "s1", 1, 1, true)],
                ),
            ]),
        );
        assert_eq!(
            (idx.len(), idx.total_watched(), idx.all_watched()),
            (4, 1, false)
        );
        assert_eq!(
            idx.next_unwatched_or_first()
                .map(|(e, r)| (e.id.as_deref(), r)),
            Some((Some("s1e2"), false))
        );
        assert_eq!(idx.set_watched("s1e2", true), Some(("s1".into(), true)));
        assert_eq!(idx.season_watched_summary("s1"), Some((2, 2)));
        assert_eq!(idx.set_watched("s2e1", true), Some(("s2".into(), false)));
        assert_eq!(idx.set_watched("s2e2", true), Some(("s2".into(), true)));
        assert!(idx.all_watched());
        assert_eq!(
            idx.next_unwatched_or_first()
                .map(|(e, r)| (e.id.as_deref(), r)),
            Some((Some("s1e1"), true))
        );
    }

    fn count_widgets(w: &impl IsA<gtk::Widget>) -> usize {
        1 + crate::ui::children(w)
            .iter()
            .map(count_widgets)
            .sum::<usize>()
    }

    fn has_css_node(w: &impl IsA<gtk::Widget>, name: &str) -> bool {
        w.css_name() == name || crate::ui::children(w).iter().any(|c| has_css_node(c, name))
    }

    fn settle(ms: u64) {
        let ctx = glib::MainContext::default();
        let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < until {
            while ctx.pending() {
                ctx.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn virtualized_episode_lists_bound_widgets_and_avoid_row_nodes_in_editorial() {
        adw::init().unwrap();
        let (api, _) = Api::new(crate::api::Client::new("http://127.0.0.1:1", "test".into()));
        let episodes: Vec<_> = (0..500)
            .map(|i| Arc::new(ep(&format!("ep-{i}"), "s1", 1, i as i64 + 1, i % 4 == 0)))
            .collect();

        for style in [EpisodeListStyle::Clean, EpisodeListStyle::Editorial] {
            let list = EpisodeListView::new(api.clone(), style);
            let header = gtk::Box::new(gtk::Orientation::Vertical, 0);
            header.set_size_request(-1, 360);
            let scroller = gtk::ScrolledWindow::new();
            scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
            scroller.set_child(Some(&HeaderListScrollable::new(&header, &list.grid)));
            let window = gtk::Window::builder()
                .default_width(1600)
                .default_height(900)
                .child(&scroller)
                .build();
            window.present();
            settle(60);

            list.set_episodes(&episodes, fully_watched);
            window.allocate(1600, 900, -1, None);
            settle(120);

            assert!(count_widgets(&list.grid) < 1800);
            if style == EpisodeListStyle::Editorial {
                assert!(!has_css_node(&list.grid, "row"));
            }

            let vadj = scroller.vadjustment();
            assert!(vadj.upper() > 15_000.0);
            vadj.set_value(10_000.0);
            settle(120);
            assert!(count_widgets(&list.grid) < 1800);

            let inner_vadj = list.grid.vadjustment().unwrap();
            inner_vadj.set_value(4_000.0);
            settle(80);
            assert!((vadj.value() - 4_360.0).abs() < 2.0);
            window.allocate(1600, 900, -1, None);
            settle(60);
            assert!((inner_vadj.value() - 4_000.0).abs() < 2.0);

            list.sync_watched(|id| (id == "ep-1").then_some(true));
            vadj.set_value(0.0);
            settle(120);
            assert_eq!(list.watched_summary(), (500, 126));
            window.close();
        }
    }
}
