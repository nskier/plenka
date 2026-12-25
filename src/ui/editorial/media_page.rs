use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use adw::{glib, gtk, prelude::*};
use gtk::subclass::prelude::*;

use crate::api::{models::BaseItemDto, Api};
use crate::ui::async_image::AsyncImage;
use crate::ui::palette::{self, CanvasPalette};
use crate::ui::virtual_list::HeaderListScrollable;

#[derive(Clone)]
pub struct PageLoad {
    epoch: u64,
    session: u64,
    current: Arc<AtomicU64>,
}

impl PageLoad {
    pub fn is_current(&self, api: &Api) -> bool {
        self.current.load(Ordering::SeqCst) == self.epoch && api.generation() == self.session
    }
}

#[derive(Clone)]
pub struct MediaPage {
    pub widget: adw::BreakpointBin,
    pub scroll: gtk::ScrolledWindow,
    standard_breakpoint: adw::Breakpoint,
    medium_breakpoint: adw::Breakpoint,
    compact_breakpoint: adw::Breakpoint,
    state: Rc<PageState>,
}

type PaletteListeners = Rc<RefCell<Vec<Box<dyn Fn(Option<CanvasPalette>)>>>>;
type ShortViewportListeners = Rc<RefCell<Vec<Box<dyn Fn(bool)>>>>;

const SHORT_VIEWPORT_MAX_HEIGHT: i32 = 740;

struct PageState {
    background: EditorialCanvas,
    image: AsyncImage,
    top_spacer: gtk::Box,
    virtual_container: Option<HeaderListScrollable>,
    tall_hero: bool,
    item_loaded: Rc<Cell<bool>>,
    last_viewport_width: Rc<Cell<i32>>,
    epoch: Arc<AtomicU64>,
    identity: RefCell<Option<(u64, String)>>,
    source: RefCell<Option<(String, Option<String>)>>,
    palette: Rc<Cell<Option<CanvasPalette>>>,
    palette_listeners: PaletteListeners,
    short_viewport: Rc<Cell<bool>>,
    short_viewport_listeners: ShortViewportListeners,
}

impl Drop for PageState {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }
}

impl MediaPage {
    pub fn new(hero: &gtk::Box, body: &gtk::Box) -> Self {
        Self::build(hero, body, None::<&gtk::GridView>, true)
    }

    pub fn new_with_virtual_list(
        hero: &gtk::Box,
        body: &gtk::Box,
        list: &(impl IsA<gtk::Widget> + IsA<gtk::Scrollable>),
    ) -> Self {
        Self::build(hero, body, Some(list), true)
    }

    /// Variant for browse pages like Home where shelves should stay high above the fold.
    pub fn new_showcase(hero: &gtk::Box, body: &gtk::Box) -> Self {
        Self::build(hero, body, None::<&gtk::GridView>, false)
    }

    fn build(
        hero: &gtk::Box,
        body: &gtk::Box,
        list: Option<&(impl IsA<gtk::Widget> + IsA<gtk::Scrollable>)>,
        tall_hero: bool,
    ) -> Self {
        crate::ui::style::ensure_registered();

        hero.add_css_class("editorial-hero");
        hero.set_valign(gtk::Align::Start);
        body.add_css_class("editorial-sections");
        body.set_valign(gtk::Align::Start);

        let top_spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        top_spacer.set_can_target(false);
        top_spacer.set_size_request(-1, if tall_hero { 180 } else { 140 });
        top_spacer.set_vexpand(tall_hero);

        let document = gtk::Box::new(gtk::Orientation::Vertical, 0);
        document.set_valign(if tall_hero {
            gtk::Align::Fill
        } else {
            gtk::Align::Start
        });
        document.set_hexpand(true);
        document.set_vexpand(tall_hero);
        document.set_margin_start(56);
        document.set_margin_end(56);
        document.append(&top_spacer);
        document.append(hero);
        document.append(body);

        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_hexpand(true);
        scroll.set_vexpand(true);
        scroll.add_css_class("media-page-scroll");

        let virtual_container = if let Some(list) = list {
            let container = HeaderListScrollable::new(&document, list);
            container.set_bottom_margin(if tall_hero { 40 } else { 56 });
            container.set_bottom_anchor(tall_hero);
            scroll.set_child(Some(&container));
            Some(container)
        } else {
            document.set_margin_bottom(if tall_hero { 40 } else { 56 });
            scroll.set_child(Some(&document));
            None
        };

        let image = AsyncImage::new();
        let background = EditorialCanvas::new(&image.picture, tall_hero);

        let layers = gtk::Overlay::new();
        layers.set_hexpand(true);
        layers.set_vexpand(true);
        layers.set_child(Some(&background));
        layers.add_overlay(&scroll);
        layers.set_measure_overlay(&scroll, true);
        layers.set_clip_overlay(&scroll, true);

        let widget = adw::BreakpointBin::new();
        widget.add_css_class("editorial-page");
        widget.set_size_request(240, 1);
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        widget.set_child(Some(&layers));

        let item_loaded = Rc::new(Cell::new(true));
        let last_viewport_width = Rc::new(Cell::new(0i32));
        let short_viewport = Rc::new(Cell::new(false));
        let short_viewport_listeners: ShortViewportListeners = Rc::new(RefCell::new(Vec::new()));

        // Adapt top spacing, bottom-anchoring, and short-viewport density to
        // viewport dimensions:
        // - Tall monitors (1080p/1440p/4K): short-content pages (movies,
        //   single-shelf episodes) expand `top_spacer` so content anchors near
        //   the bottom with zero dead void while the full backdrop shines above.
        // - Wide-but-short monitors (e.g. 1920x620 tiled windows): compact
        //   `min_top`, tighter vertical padding, and height-capped Clear Logos
        //   keep the hero and metadata immediately visible above the fold.
        {
            let spacer_weak = top_spacer.downgrade();
            let doc_weak = document.downgrade();
            let container_weak = virtual_container.as_ref().map(|c| c.downgrade());
            let root_weak = widget.downgrade();
            let item_loaded = item_loaded.clone();
            let last_viewport_width = last_viewport_width.clone();
            let short_viewport = short_viewport.clone();
            let short_listeners = short_viewport_listeners.clone();
            let last_min_top = Rc::new(Cell::new(-1i32));
            let last_expand = Rc::new(Cell::new(tall_hero));
            let last_margin_bottom = Rc::new(Cell::new(if tall_hero { 40 } else { 56 }));
            background.set_on_viewport_resize(move |w, h| {
                last_viewport_width.set(w);
                let min_top = if w <= 720 {
                    (((h as f32 - 420.0) * 0.14 + 64.0).round() as i32).clamp(64, 92)
                } else if tall_hero {
                    (((h as f32 - 580.0) * 0.36 + 68.0).round() as i32).clamp(68, 360)
                } else {
                    (((h as f32 - 580.0) * 0.24 + 64.0).round() as i32).clamp(64, 220)
                };
                let is_short = h <= SHORT_VIEWPORT_MAX_HEIGHT;
                let should_expand = tall_hero && w > 720 && item_loaded.get();
                let target_margin_bottom = if is_short {
                    28
                } else if tall_hero {
                    40
                } else {
                    56
                };

                let top_changed = (min_top - last_min_top.get()).abs() >= 4;
                let expand_changed = should_expand != last_expand.get();
                let short_changed = is_short != short_viewport.get();
                let bottom_changed = target_margin_bottom != last_margin_bottom.get();
                if !top_changed && !expand_changed && !short_changed && !bottom_changed {
                    return;
                }
                if top_changed {
                    last_min_top.set(min_top);
                }
                last_expand.set(should_expand);
                last_margin_bottom.set(target_margin_bottom);
                short_viewport.set(is_short);

                let spacer_weak = spacer_weak.clone();
                let doc_weak = doc_weak.clone();
                let container_weak = container_weak.clone();
                let root_weak = root_weak.clone();
                let short_listeners = short_listeners.clone();
                let item_loaded = item_loaded.clone();
                glib::idle_add_local_once(move || {
                    let expand_now = tall_hero && w > 720 && item_loaded.get();
                    if let Some(spacer) = spacer_weak.upgrade() {
                        if top_changed {
                            spacer.set_size_request(-1, min_top);
                        }
                        if expand_changed {
                            spacer.set_vexpand(expand_now);
                        }
                    }
                    if let Some(container) = container_weak.as_ref().and_then(|c| c.upgrade()) {
                        if expand_changed {
                            container.set_bottom_anchor(expand_now);
                        }
                        if bottom_changed {
                            container.set_bottom_margin(target_margin_bottom);
                        }
                    } else if bottom_changed {
                        if let Some(doc) = doc_weak.upgrade() {
                            doc.set_margin_bottom(target_margin_bottom);
                        }
                    }
                    if short_changed {
                        if let Some(root) = root_weak.upgrade() {
                            if is_short {
                                root.add_css_class("short-viewport");
                            } else {
                                root.remove_css_class("short-viewport");
                            }
                        }
                        for cb in short_listeners.borrow().iter() {
                            cb(is_short);
                        }
                    }
                });
            });
        }

        // Drive subtle backdrop parallax as the page scrolls.
        {
            let bg_weak = background.downgrade();
            scroll.vadjustment().connect_value_changed(move |adj| {
                if let Some(bg) = bg_weak.upgrade() {
                    bg.set_scroll_offset(adj.value());
                }
            });
        }

        let palette_cell = Rc::new(Cell::new(None));
        let palette_listeners: PaletteListeners = Rc::new(RefCell::new(Vec::new()));

        // Propagate extracted dominant palette polarity (.canvas-light / .canvas-dark)
        // onto the root editorial page and notify external listeners (e.g. App bars).
        {
            let root_weak = widget.downgrade();
            let palette_cell = palette_cell.clone();
            let listeners = palette_listeners.clone();
            background.set_on_palette_change(move |pal| {
                palette_cell.set(pal);
                if let Some(root) = root_weak.upgrade() {
                    palette::apply_polarity_class(&root, pal);
                }
                for cb in listeners.borrow().iter() {
                    cb(pal);
                }
            });
        }

        // Breakpoints are evaluated in order; the last matching breakpoint applies.
        let standard =
            adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 1519px").unwrap());
        standard.add_setter(&document, "margin-start", Some(&40i32.to_value()));
        standard.add_setter(&document, "margin-end", Some(&40i32.to_value()));
        widget.add_breakpoint(standard.clone());

        let medium =
            adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 920px").unwrap());
        medium.add_setter(&document, "margin-start", Some(&26i32.to_value()));
        medium.add_setter(&document, "margin-end", Some(&26i32.to_value()));
        widget.add_breakpoint(medium.clone());

        let compact =
            adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 720px").unwrap());
        compact.add_setter(&document, "margin-start", Some(&18i32.to_value()));
        compact.add_setter(&document, "margin-end", Some(&18i32.to_value()));
        compact.add_setter(
            hero,
            "css-classes",
            Some(&["editorial-hero", "compact"].to_value()),
        );
        widget.add_breakpoint(compact.clone());

        Self {
            widget,
            scroll,
            standard_breakpoint: standard,
            medium_breakpoint: medium,
            compact_breakpoint: compact,
            state: Rc::new(PageState {
                background,
                image,
                top_spacer,
                virtual_container,
                tall_hero,
                item_loaded,
                last_viewport_width,
                epoch: Arc::new(AtomicU64::new(0)),
                identity: RefCell::new(None),
                source: RefCell::new(None),
                palette: palette_cell,
                palette_listeners,
                short_viewport,
                short_viewport_listeners,
            }),
        }
    }

    pub fn current_palette(&self) -> Option<CanvasPalette> {
        self.state.palette.get()
    }

    pub fn connect_palette_changed<F>(&self, on_change: F)
    where
        F: Fn(Option<CanvasPalette>) + 'static,
    {
        self.state
            .palette_listeners
            .borrow_mut()
            .push(Box::new(on_change));
    }

    pub fn is_short_viewport(&self) -> bool {
        self.state.short_viewport.get()
    }

    pub fn connect_short_viewport<F>(&self, on_change: F)
    where
        F: Fn(bool) + 'static,
    {
        self.state
            .short_viewport_listeners
            .borrow_mut()
            .push(Box::new(on_change));
    }

    /// Fires when width drops to `<= 720px` (compact/mobile-like widths).
    pub fn connect_compact<F>(&self, on_change: F)
    where
        F: Fn(bool) + 'static,
    {
        let on_change = Rc::new(on_change);
        let on_apply = on_change.clone();
        self.compact_breakpoint
            .connect_apply(move |_| on_apply(true));
        self.compact_breakpoint
            .connect_unapply(move |_| on_change(false));
    }

    /// Fires when width drops to `<= 920px` (either medium or compact breakpoint active).
    pub fn connect_medium_or_smaller<F>(&self, on_change: F)
    where
        F: Fn(bool) + 'static,
    {
        let medium_active = Rc::new(Cell::new(false));
        let compact_active = Rc::new(Cell::new(false));
        let on_change = Rc::new(on_change);

        {
            let m = medium_active.clone();
            let c = compact_active.clone();
            let cb = on_change.clone();
            self.medium_breakpoint.connect_apply(move |_| {
                m.set(true);
                cb(m.get() || c.get());
            });
        }
        {
            let m = medium_active.clone();
            let c = compact_active.clone();
            let cb = on_change.clone();
            self.medium_breakpoint.connect_unapply(move |_| {
                m.set(false);
                cb(m.get() || c.get());
            });
        }
        {
            let m = medium_active.clone();
            let c = compact_active.clone();
            let cb = on_change.clone();
            self.compact_breakpoint.connect_apply(move |_| {
                c.set(true);
                cb(m.get() || c.get());
            });
        }
        {
            let m = medium_active;
            let c = compact_active;
            let cb = on_change;
            self.compact_breakpoint.connect_unapply(move |_| {
                c.set(false);
                cb(m.get() || c.get());
            });
        }
    }

    /// Fires with `true` when the viewport is large (`>= 1520px`, no max-width
    /// breakpoint active) and `false` otherwise.
    pub fn connect_large_screen<F>(&self, on_change: F)
    where
        F: Fn(bool) + 'static,
    {
        let s_active = Rc::new(Cell::new(false));
        let m_active = Rc::new(Cell::new(false));
        let c_active = Rc::new(Cell::new(false));
        let on_change = Rc::new(on_change);
        let notify = {
            let s = s_active.clone();
            let m = m_active.clone();
            let c = c_active.clone();
            let cb = on_change.clone();
            Rc::new(move || cb(!(s.get() || m.get() || c.get())))
        };
        for (bp, flag) in [
            (&self.standard_breakpoint, s_active),
            (&self.medium_breakpoint, m_active),
            (&self.compact_breakpoint, c_active),
        ] {
            let f_apply = flag.clone();
            let n_apply = notify.clone();
            bp.connect_apply(move |_| {
                f_apply.set(true);
                n_apply();
            });
            let f_unapply = flag;
            let n_unapply = notify.clone();
            bp.connect_unapply(move |_| {
                f_unapply.set(false);
                n_unapply();
            });
        }
    }

    pub fn begin(&self, api: &Api, item_id: &str) -> PageLoad {
        let (_, session) = api.snapshot_with_generation();
        let identity = (session, item_id.to_string());
        if self.state.identity.borrow().as_ref() != Some(&identity) {
            self.clear_backdrop();
            *self.state.identity.borrow_mut() = Some(identity);
            self.state.item_loaded.set(false);
            self.state.top_spacer.set_vexpand(false);
            if let Some(container) = &self.state.virtual_container {
                container.set_bottom_anchor(false);
            }
            self.scroll.vadjustment().set_value(0.0);
        }
        let epoch = self.state.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        PageLoad {
            epoch,
            session,
            current: self.state.epoch.clone(),
        }
    }

    pub fn clear_backdrop(&self) {
        self.state.image.clear();
        self.state.background.clear_palette();
        *self.state.source.borrow_mut() = None;
    }

    pub fn set_item(&self, api: &Api, item: &BaseItemDto) {
        if !self
            .state
            .identity
            .borrow()
            .as_ref()
            .is_some_and(|(generation, _)| *generation == api.generation())
        {
            return;
        }
        self.state.item_loaded.set(true);
        let width = self.state.last_viewport_width.get();
        let should_expand = self.state.tall_hero && (width == 0 || width > 720);
        self.state.top_spacer.set_vexpand(should_expand);
        if let Some(container) = &self.state.virtual_container {
            container.set_bottom_anchor(should_expand);
        }
        self.set_backdrop_for_item(api, item);
    }

    /// Directly load a backdrop + adaptive dominant palette for an item without
    /// requiring a prior `begin()` identity (used by HomeView's hero spotlight).
    pub fn set_backdrop_for_item(&self, api: &Api, item: &BaseItemDto) {
        let source = backdrop_source(item);
        if *self.state.source.borrow() == source {
            return;
        }
        self.state.image.clear();
        self.state.background.clear_palette();
        if let Some((id, tag)) = &source {
            self.state
                .image
                .load_item_image(api, id, "Backdrop", tag.clone(), 1600);
        }
        *self.state.source.borrow_mut() = source;
    }

    /// Manually assign a backdrop texture (useful in offline layout/visual tests).
    #[cfg(test)]
    pub fn set_test_backdrop(&self, texture: &gtk::gdk::Texture) {
        self.state.image.picture.set_paintable(Some(texture));
    }
}

pub fn backdrop_source(item: &BaseItemDto) -> Option<(String, Option<String>)> {
    let first_tag = |tags: &Option<Vec<String>>| {
        tags.as_ref()
            .and_then(|tags| tags.iter().find(|tag| !tag.is_empty()).cloned())
    };
    let own_tag = first_tag(&item.backdrop_image_tags).or_else(|| item.image_tag("Backdrop"));
    if own_tag.is_some() {
        return item
            .id
            .as_ref()
            .filter(|id| !id.is_empty())
            .map(|id| (id.clone(), own_tag));
    }
    if let Some(id) = item
        .parent_backdrop_item_id
        .as_ref()
        .filter(|id| !id.is_empty())
    {
        return Some((id.clone(), first_tag(&item.parent_backdrop_image_tags)));
    }
    if let Some(id) = item.series_id.as_ref().filter(|id| !id.is_empty()) {
        return Some((id.clone(), None));
    }
    let id = item.id.as_ref()?.clone();
    (!id.is_empty()).then_some((id, None))
}

pub fn logo_source(item: &BaseItemDto) -> Option<(String, Option<String>)> {
    if let Some(tag) = item.image_tag("Logo").filter(|t| !t.is_empty()) {
        if let Some(id) = item.id.as_ref().filter(|id| !id.is_empty()) {
            return Some((id.clone(), Some(tag)));
        }
    }
    if let Some(id) = item
        .parent_logo_item_id
        .as_ref()
        .filter(|id| !id.is_empty())
    {
        let tag = item
            .parent_logo_image_tag
            .as_ref()
            .filter(|t| !t.is_empty())
            .cloned();
        return Some((id.clone(), tag));
    }
    None
}

/// Strictly height-and-width-bounded logo container so square/tall Clear Logos
/// never expand into huge posters on narrow viewports.
mod logo_imp {
    use super::*;

    pub struct LogoFrame {
        pub picture: OnceCell<gtk::Picture>,
        pub max_width: Cell<i32>,
        pub max_height: Cell<i32>,
    }

    impl Default for LogoFrame {
        fn default() -> Self {
            Self {
                picture: OnceCell::new(),
                max_width: Cell::new(480),
                max_height: Cell::new(165),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LogoFrame {
        const NAME: &'static str = "JellyfinEditorialLogoFrame";
        type Type = super::LogoFrame;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for LogoFrame {
        fn dispose(&self) {
            if let Some(picture) = self.picture.get() {
                if picture.parent().is_some() {
                    picture.unparent();
                }
            }
        }
    }

    impl LogoFrame {
        fn fitted_size(&self, avail_w: i32) -> (i32, i32) {
            let max_w = if avail_w > 0 {
                avail_w.min(self.max_width.get())
            } else {
                self.max_width.get()
            }
            .max(1) as f64;
            let max_h = self.max_height.get().max(1) as f64;
            let aspect = self
                .picture
                .get()
                .and_then(|p| p.paintable())
                .and_then(|p| {
                    let (w, h) = (p.intrinsic_width(), p.intrinsic_height());
                    (w > 0 && h > 0).then_some(w as f64 / h as f64)
                })
                .unwrap_or(3.0);
            let (w, h) = if max_w / max_h >= aspect {
                (max_h * aspect, max_h)
            } else {
                (max_w, max_w / aspect)
            };
            (w.round().max(1.0) as i32, h.round().max(1.0) as i32)
        }
    }

    impl WidgetImpl for LogoFrame {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            if orientation == gtk::Orientation::Horizontal {
                let (w, _) = self.fitted_size(-1);
                (0, w, -1, -1)
            } else {
                let (_, h) = self.fitted_size(for_size);
                (h, h, -1, -1)
            }
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            if let Some(picture) = self.picture.get() {
                let (w, h) = self.fitted_size(width);
                let alloc_w = w.min(width).max(0);
                let alloc_h = h.min(height).max(0);
                picture.allocate(alloc_w, alloc_h, -1, None);
            }
        }
    }
}

glib::wrapper! {
    pub struct LogoFrame(ObjectSubclass<logo_imp::LogoFrame>)
        @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl LogoFrame {
    fn new(picture: &gtk::Picture) -> Self {
        let widget: Self = glib::Object::new();
        widget.set_halign(gtk::Align::Start);
        widget.set_valign(gtk::Align::End);
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_halign(gtk::Align::Start);
        picture.set_valign(gtk::Align::End);
        picture.set_parent(&widget);
        widget.imp().picture.set(picture.clone()).unwrap();

        let weak = widget.downgrade();
        picture.connect_paintable_notify(move |_| {
            if let Some(frame) = weak.upgrade() {
                frame.queue_resize();
            }
        });
        widget
    }

    fn set_bounds(&self, max_width: i32, max_height: i32) {
        self.imp().max_width.set(max_width.max(1));
        self.imp().max_height.set(max_height.max(1));
        self.queue_resize();
    }
}

/// Editorial hero headline that displays a bounded Jellyfin Clear Logo when
/// available and falls back seamlessly to bold display typography.
#[derive(Clone)]
pub struct HeroTitle {
    pub widget: gtk::Stack,
    logo: AsyncImage,
    logo_frame: LogoFrame,
    label: gtk::Label,
}

impl HeroTitle {
    pub fn new() -> Self {
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_wrap(true);
        label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        label.add_css_class("editorial-display-title");

        let logo = AsyncImage::new();
        let logo_frame = LogoFrame::new(&logo.picture);
        logo_frame.set_bounds(480, 165);

        let stack = gtk::Stack::new();
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);
        stack.set_halign(gtk::Align::Start);
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_transition_duration(180);
        stack.add_named(&label, Some("text"));
        stack.add_named(&logo_frame, Some("logo"));
        stack.set_visible_child_name("text");

        let stack_weak = stack.downgrade();
        logo.picture.connect_paintable_notify(move |picture| {
            let Some(stack) = stack_weak.upgrade() else {
                return;
            };
            if picture.paintable().is_some() {
                stack.set_visible_child_name("logo");
            } else {
                stack.set_visible_child_name("text");
            }
        });

        Self {
            widget: stack,
            logo,
            logo_frame,
            label,
        }
    }

    pub fn bind_responsive(&self, page: &MediaPage) {
        let is_medium = Rc::new(Cell::new(false));
        let is_compact = Rc::new(Cell::new(false));
        let is_short = Rc::new(Cell::new(page.is_short_viewport()));
        let update = {
            let frame_weak = self.logo_frame.downgrade();
            let is_medium = is_medium.clone();
            let is_compact = is_compact.clone();
            let is_short = is_short.clone();
            Rc::new(move || {
                let Some(frame) = frame_weak.upgrade() else {
                    return;
                };
                if is_compact.get() {
                    if is_short.get() {
                        frame.set_bounds(240, 88);
                    } else {
                        frame.set_bounds(260, 115);
                    }
                } else if is_short.get() {
                    frame.set_bounds(340, 96);
                } else if is_medium.get() {
                    frame.set_bounds(360, 135);
                } else {
                    frame.set_bounds(480, 165);
                }
            })
        };
        {
            let is_medium = is_medium.clone();
            let update = update.clone();
            page.connect_medium_or_smaller(move |medium| {
                is_medium.set(medium);
                update();
            });
        }
        {
            let is_compact = is_compact.clone();
            let update = update.clone();
            page.connect_compact(move |compact| {
                is_compact.set(compact);
                update();
            });
        }
        {
            page.connect_short_viewport(move |short| {
                is_short.set(short);
                update();
            });
        }
    }

    pub fn set_text(&self, text: &str) {
        self.label.set_text(text);
    }

    pub fn clear_logo(&self) {
        self.logo.clear();
        self.widget.set_visible_child_name("text");
    }

    pub fn load_logo_for_item(&self, api: &Api, item: &BaseItemDto) {
        self.clear_logo();
        if let Some((id, tag)) = logo_source(item) {
            self.logo.load_item_image(api, &id, "Logo", tag, 640);
        }
    }

    pub fn label(&self) -> &gtk::Label {
        &self.label
    }
}

impl Default for HeroTitle {
    fn default() -> Self {
        Self::new()
    }
}

/// Editorial metadata spec strip (bold top rule, subtle bottom rule, and clean
/// uppercase label/value cells). Vertical dividers collapse cleanly on compact
/// screens so wrapped lines never leave orphan leading rules.
pub fn populate_spec_strip(strip: &adw::WrapBox, items: &[(String, String)]) {
    for child in crate::ui::children(strip) {
        strip.remove(&child);
    }
    for (idx, (label_text, value_text)) in items.iter().enumerate() {
        let k = gtk::Label::new(Some(label_text));
        k.set_xalign(0.0);
        k.add_css_class("editorial-spec-label");

        let v = gtk::Label::new(Some(value_text));
        v.set_xalign(0.0);
        v.set_ellipsize(gtk::pango::EllipsizeMode::End);
        v.set_max_width_chars(24);
        v.add_css_class("editorial-spec-value");
        v.add_css_class("numeric");

        let cell = gtk::Box::new(gtk::Orientation::Vertical, 4);
        cell.add_css_class("editorial-spec-cell");
        cell.set_hexpand(!strip.has_css_class("wrapped"));
        if idx > 0 {
            cell.add_css_class("with-divider");
        }
        cell.append(&k);
        cell.append(&v);
        strip.append(&cell);
    }
    strip.set_visible(!items.is_empty());
}

pub fn make_spec_strip(page: &MediaPage) -> adw::WrapBox {
    let strip = adw::WrapBox::new();
    strip.set_child_spacing(0);
    strip.set_line_spacing(14);
    strip.set_hexpand(true);
    strip.set_halign(gtk::Align::Fill);
    strip.add_css_class("editorial-spec-strip");
    strip.set_visible(false);

    let strip_weak = strip.downgrade();
    page.connect_medium_or_smaller(move |narrow| {
        if let Some(strip) = strip_weak.upgrade() {
            if narrow {
                strip.add_css_class("wrapped");
            } else {
                strip.remove_css_class("wrapped");
            }
            for child in crate::ui::children(&strip) {
                child.set_hexpand(!narrow);
            }
        }
    });
    strip
}

/// A 2-column editorial band (quiet uppercase label rail on the left, main
/// content on the right) for prose/settings; collapses to full-width stacked
/// layout at `<= 920px` so half-screen split windows stay spacious.
pub struct EditorialBand {
    pub widget: gtk::Box,
    pub rail_label: gtk::Label,
}

impl EditorialBand {
    pub fn new(page: &MediaPage, title: &str, content: &impl IsA<gtk::Widget>) -> Self {
        let rail_label = gtk::Label::new(Some(title));
        rail_label.set_xalign(0.0);
        rail_label.set_valign(gtk::Align::Start);
        rail_label.set_size_request(156, -1);
        rail_label.add_css_class("editorial-rail-label");

        let band = gtk::Box::new(gtk::Orientation::Horizontal, 24);
        band.add_css_class("editorial-band");
        band.set_hexpand(true);
        band.append(&rail_label);
        band.append(content);

        let band_weak = band.downgrade();
        let label_weak = rail_label.downgrade();
        page.connect_medium_or_smaller(move |stacked| {
            if let (Some(band), Some(label)) = (band_weak.upgrade(), label_weak.upgrade()) {
                band.set_orientation(if stacked {
                    gtk::Orientation::Vertical
                } else {
                    gtk::Orientation::Horizontal
                });
                band.set_spacing(if stacked { 12 } else { 24 });
                label.set_size_request(if stacked { -1 } else { 156 }, -1);
            }
        });

        Self {
            widget: band,
            rail_label,
        }
    }
}

/// Full-width editorial section (tracked uppercase heading + optional
/// right-aligned summary on the same line, with full-width content beneath)
/// so Seasons, Episodes, and horizontal shelves never feel cramped.
pub struct EditorialSection {
    pub widget: gtk::Box,
    pub heading_label: gtk::Label,
}

impl EditorialSection {
    pub fn new(
        title: &str,
        trailing: Option<&impl IsA<gtk::Widget>>,
        content: &impl IsA<gtk::Widget>,
    ) -> Self {
        let heading_label = gtk::Label::new(Some(title));
        heading_label.set_xalign(0.0);
        heading_label.set_hexpand(true);
        heading_label.add_css_class("editorial-rail-label");

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.append(&heading_label);
        if let Some(trailing) = trailing {
            header.append(trailing);
        }

        let section = gtk::Box::new(gtk::Orientation::Vertical, 14);
        section.add_css_class("editorial-band");
        section.set_hexpand(true);
        section.append(&header);
        section.append(content);

        Self {
            widget: section,
            heading_label,
        }
    }
}

/// Left-aligned details column (`max-width: 1080px`) so hero copy, spec strip,
/// About prose, and Play Settings stay crisp and scannable on 1440p/4K displays
/// without stretching across 2560px, while visual shelves below stay full-width.
pub fn wrap_details_column(content: &impl IsA<gtk::Widget>) -> adw::Clamp {
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(1080);
    clamp.set_tightening_threshold(1080);
    clamp.set_halign(gtk::Align::Start);
    clamp.set_hexpand(true);
    clamp.set_child(Some(content));
    clamp
}

type PaletteCallback = Box<dyn Fn(Option<CanvasPalette>)>;
type ResizeCallback = Box<dyn Fn(i32, i32)>;

mod canvas_imp {
    use super::*;

    #[derive(Default)]
    pub struct EditorialCanvas {
        pub picture: OnceCell<gtk::Picture>,
        pub palette: Cell<Option<CanvasPalette>>,
        pub reveal: Cell<f64>,
        pub scroll_offset: Cell<f64>,
        pub tall_hero: Cell<bool>,
        pub reveal_animation: OnceCell<adw::TimedAnimation>,
        pub on_palette_change: RefCell<Option<PaletteCallback>>,
        pub on_viewport_resize: RefCell<Option<ResizeCallback>>,
        #[cfg(test)]
        pub scroll_redraw_count: Cell<u64>,
    }

    impl EditorialCanvas {
        pub(super) fn visible_backdrop(
            &self,
            scroll_offset: f64,
        ) -> Option<(gtk::gdk::Paintable, f32, f32, f32, f32)> {
            let obj = self.obj();
            let (width, height) = (obj.width() as f32, obj.height() as f32);
            let reveal = (self.reveal.get() as f32).clamp(0.0, 1.0);
            if width <= 0.0 || height <= 0.0 || reveal <= 0.001 {
                return None;
            }
            let paintable = self.picture.get()?.paintable()?;
            let (iw, ih) = (paintable.intrinsic_width(), paintable.intrinsic_height());
            if iw <= 0 || ih <= 0 {
                return None;
            }
            let aspect = iw as f32 / ih as f32;
            let hero_height = if width <= 920.0 {
                let min_h = (height * 0.52).clamp(240.0, 400.0);
                (width / aspect).clamp(min_h, (height * 0.72).clamp(min_h, 560.0))
            } else if self.tall_hero.get() {
                (height * 0.90).clamp(320.0, 1360.0)
            } else {
                (height * 0.64).clamp(280.0, 920.0)
            };
            let parallax_y = -(scroll_offset as f32).max(0.0) * 0.45;
            let visible_bottom = (hero_height + parallax_y).min(height);
            (visible_bottom > 0.0).then_some((
                paintable,
                aspect,
                hero_height,
                parallax_y,
                visible_bottom,
            ))
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for EditorialCanvas {
        const NAME: &'static str = "JellyfinEditorialCanvas";
        type Type = super::EditorialCanvas;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for EditorialCanvas {}

    impl WidgetImpl for EditorialCanvas {
        fn measure(&self, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            (0, 0, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            if width > 0 && height > 0 {
                if let Some(cb) = self.on_viewport_resize.borrow().as_ref() {
                    cb(width, height);
                }
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let (width, height) = (obj.width() as f32, obj.height() as f32);
            if width <= 0.0 || height <= 0.0 {
                return;
            }
            let bounds = gtk::graphene::Rect::new(0.0, 0.0, width, height);
            let default_bg = obj.color();
            let reveal = (self.reveal.get() as f32).clamp(0.0, 1.0);

            let canvas_color = match self.palette.get() {
                Some(pal) if reveal >= 0.999 => pal.rgba(),
                Some(pal) => lerp_rgba(default_bg, pal.rgba(), reveal),
                None => default_bg,
            };
            snapshot.append_color(&canvas_color, &bounds);

            let Some((paintable, aspect, hero_height, parallax_y, visible_bottom)) =
                self.visible_backdrop(self.scroll_offset.get())
            else {
                return;
            };

            // Cover full-bleed on standard 16:9 / 16:10 / 21:9 displays (e.g.
            // 2560x1440 has hero_height=1296 -> max_full_bleed~3570 >= 2560),
            // while automatically right-anchoring on super-ultrawide or
            // wide-but-short windows (e.g. 2560x620) so artwork stays well-
            // composed instead of zooming into the top strip.
            let max_full_bleed = (hero_height * aspect * 1.55).max(960.0);
            let (frame_x, frame_w) = if width > max_full_bleed + 1.0 {
                let x = (width - max_full_bleed).floor();
                (x, (width - x).ceil())
            } else {
                (0.0, width.ceil())
            };

            let (draw_w, draw_h) = if frame_w / hero_height >= aspect {
                (frame_w, frame_w / aspect)
            } else {
                (hero_height * aspect, hero_height)
            };
            let draw_x = frame_x + (frame_w - draw_w) * 0.5;
            // Anchor at the top so portraits/faces are never sliced off.
            let draw_y = parallax_y;

            let hero_clip = gtk::graphene::Rect::new(frame_x, 0.0, frame_w, visible_bottom);
            snapshot.push_clip(&hero_clip);
            snapshot.save();
            snapshot.translate(&gtk::graphene::Point::new(draw_x, draw_y));
            if reveal < 0.999 {
                snapshot.push_opacity(reveal as f64);
                paintable.snapshot(snapshot, draw_w as f64, draw_h as f64);
                snapshot.pop();
            } else {
                paintable.snapshot(snapshot, draw_w as f64, draw_h as f64);
            }
            snapshot.restore();
            snapshot.pop();

            let mut clear = canvas_color;
            clear.set_alpha(0.0);
            let stop = |a: f32| {
                let mut c = canvas_color;
                c.set_alpha(a);
                c
            };

            // Draw fades OUTSIDE hero_clip with an explicit opaque overlap past
            // frame_x and visible_bottom so GPU subpixel anti-aliasing can NEVER
            // produce a 1px hairline seam along the image boundary.
            if frame_x > 0.5 {
                let fade_w = (frame_w * 0.48).clamp(360.0, 920.0).min(frame_w);
                let start_x = (frame_x - 4.0).max(0.0);
                let total_w = (frame_x - start_x) + fade_w;
                snapshot.append_linear_gradient(
                    &gtk::graphene::Rect::new(start_x, 0.0, total_w, visible_bottom + 2.0),
                    &gtk::graphene::Point::new(start_x, 0.0),
                    &gtk::graphene::Point::new(start_x + total_w, 0.0),
                    &[
                        gtk::gsk::ColorStop::new(0.0, canvas_color),
                        gtk::gsk::ColorStop::new(0.08, canvas_color),
                        gtk::gsk::ColorStop::new(0.22, stop(0.94)),
                        gtk::gsk::ColorStop::new(0.42, stop(0.70)),
                        gtk::gsk::ColorStop::new(0.64, stop(0.36)),
                        gtk::gsk::ColorStop::new(0.84, stop(0.11)),
                        gtk::gsk::ColorStop::new(1.0, clear),
                    ],
                );
            } else {
                // Soft left readability veil strictly behind the left-aligned
                // hero & details column, leaving the right artwork vivid.
                let left_end = (width * 0.52).clamp(360.0, 1280.0).min(width);
                snapshot.append_linear_gradient(
                    &gtk::graphene::Rect::new(0.0, 0.0, left_end, visible_bottom + 2.0),
                    &gtk::graphene::Point::new(0.0, 0.0),
                    &gtk::graphene::Point::new(left_end, 0.0),
                    &[
                        gtk::gsk::ColorStop::new(0.0, stop(0.78)),
                        gtk::gsk::ColorStop::new(0.42, stop(0.42)),
                        gtk::gsk::ColorStop::new(0.74, stop(0.14)),
                        gtk::gsk::ColorStop::new(1.0, clear),
                    ],
                );
            }

            // Silky smoothstep bottom melt with opaque overlap past visible_bottom.
            let melt_top = (hero_height * 0.38 + parallax_y).max(0.0);
            let melt_bottom = (visible_bottom + 2.0).min(height);
            if melt_bottom > melt_top {
                snapshot.append_linear_gradient(
                    &gtk::graphene::Rect::new(0.0, melt_top, width, melt_bottom - melt_top),
                    &gtk::graphene::Point::new(0.0, melt_top),
                    &gtk::graphene::Point::new(0.0, melt_bottom),
                    &[
                        gtk::gsk::ColorStop::new(0.0, clear),
                        gtk::gsk::ColorStop::new(0.24, stop(0.12)),
                        gtk::gsk::ColorStop::new(0.48, stop(0.40)),
                        gtk::gsk::ColorStop::new(0.72, stop(0.76)),
                        gtk::gsk::ColorStop::new(0.90, stop(0.96)),
                        gtk::gsk::ColorStop::new(0.96, canvas_color),
                        gtk::gsk::ColorStop::new(1.0, canvas_color),
                    ],
                );
            }

            // Subtle full-width top readability whisper across the ENTIRE 0..width
            // (never clipped to frame_x..frame_w, so it can never form side seams).
            let top_band = 72.0_f32.min(height);
            let is_light = self.palette.get().is_some_and(|p| p.is_light);
            let top_tint = if is_light {
                gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 0.20)
            } else {
                gtk::gdk::RGBA::new(0.0, 0.0, 0.0, 0.24)
            };
            let top_clear =
                gtk::gdk::RGBA::new(top_tint.red(), top_tint.green(), top_tint.blue(), 0.0);
            snapshot.append_linear_gradient(
                &gtk::graphene::Rect::new(0.0, 0.0, width, top_band),
                &gtk::graphene::Point::new(0.0, 0.0),
                &gtk::graphene::Point::new(0.0, top_band),
                &[
                    gtk::gsk::ColorStop::new(0.0, top_tint),
                    gtk::gsk::ColorStop::new(1.0, top_clear),
                ],
            );
        }
    }
}

fn lerp_rgba(a: gtk::gdk::RGBA, b: gtk::gdk::RGBA, t: f32) -> gtk::gdk::RGBA {
    let t = t.clamp(0.0, 1.0);
    gtk::gdk::RGBA::new(
        a.red() + (b.red() - a.red()) * t,
        a.green() + (b.green() - a.green()) * t,
        a.blue() + (b.blue() - a.blue()) * t,
        1.0,
    )
}

glib::wrapper! {
    pub struct EditorialCanvas(ObjectSubclass<canvas_imp::EditorialCanvas>)
        @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl EditorialCanvas {
    pub fn new(picture: &gtk::Picture, tall_hero: bool) -> Self {
        let widget: Self = glib::Object::new();
        widget.add_css_class("media-page-background");
        widget.set_can_target(false);
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        widget.imp().picture.set(picture.clone()).unwrap();
        widget.imp().tall_hero.set(tall_hero);

        let weak = widget.downgrade();
        let reveal_target = adw::CallbackAnimationTarget::new(move |value| {
            if let Some(widget) = weak.upgrade() {
                widget.imp().reveal.set(value);
                widget.queue_draw();
            }
        });
        let reveal_animation = adw::TimedAnimation::new(&widget, 0.0, 1.0, 260, reveal_target);
        reveal_animation.set_easing(adw::Easing::EaseOutCubic);
        widget.imp().reveal_animation.set(reveal_animation).unwrap();

        let weak = widget.downgrade();
        picture.connect_paintable_notify(move |picture| {
            let Some(widget) = weak.upgrade() else {
                return;
            };
            let extracted = picture
                .paintable()
                .and_then(|p| p.downcast::<gtk::gdk::Texture>().ok())
                .and_then(|tex| CanvasPalette::extract_from_texture(&tex));
            widget.imp().palette.set(extracted);
            if let Some(cb) = widget.imp().on_palette_change.borrow().as_ref() {
                cb(extracted);
            }
            if let Some(anim) = widget.imp().reveal_animation.get() {
                anim.pause();
                if picture.paintable().is_some() {
                    widget.imp().reveal.set(0.0);
                    anim.set_value_from(0.0);
                    anim.set_value_to(1.0);
                    anim.play();
                } else {
                    widget.imp().reveal.set(0.0);
                }
            }
            widget.queue_draw();
        });

        if let Some(tex) = picture
            .paintable()
            .and_then(|p| p.downcast::<gtk::gdk::Texture>().ok())
        {
            widget
                .imp()
                .palette
                .set(CanvasPalette::extract_from_texture(&tex));
            widget.imp().reveal.set(1.0);
        }

        widget
    }

    pub fn set_scroll_offset(&self, offset: f64) {
        let imp = self.imp();
        let prev = imp.scroll_offset.get();
        if (prev - offset).abs() < f64::EPSILON {
            return;
        }
        let was_visible = imp.visible_backdrop(prev).is_some();
        imp.scroll_offset.set(offset);
        if was_visible || imp.visible_backdrop(offset).is_some() {
            #[cfg(test)]
            imp.scroll_redraw_count
                .set(imp.scroll_redraw_count.get() + 1);
            self.queue_draw();
        }
    }

    #[cfg(test)]
    pub(crate) fn scroll_redraw_count(&self) -> u64 {
        self.imp().scroll_redraw_count.get()
    }

    pub fn clear_palette(&self) {
        self.imp().palette.set(None);
        self.imp().reveal.set(0.0);
        if let Some(cb) = self.imp().on_palette_change.borrow().as_ref() {
            cb(None);
        }
        self.queue_draw();
    }

    pub fn set_on_palette_change<F>(&self, f: F)
    where
        F: Fn(Option<CanvasPalette>) + 'static,
    {
        *self.imp().on_palette_change.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_on_viewport_resize<F>(&self, f: F)
    where
        F: Fn(i32, i32) + 'static,
    {
        *self.imp().on_viewport_resize.borrow_mut() = Some(Box::new(f));
    }
}

#[cfg(test)]
mod logo_tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn square_logo_stays_strictly_height_bounded_in_wide_and_compact_modes() {
        adw::init().unwrap();
        let hero = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let title = HeroTitle::new();
        hero.append(&title.widget);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let page = MediaPage::new(&hero, &body);
        title.bind_responsive(&page);

        let square = glib::Bytes::from_owned([255u8; 500 * 500 * 4].to_vec());
        let tex = gtk::gdk::MemoryTexture::new(
            500,
            500,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &square,
            500 * 4,
        );
        title.logo.picture.set_paintable(Some(&tex));

        let (_, wide_w, _, _) = title.logo_frame.measure(gtk::Orientation::Horizontal, -1);
        let (_, wide_h, _, _) = title.logo_frame.measure(gtk::Orientation::Vertical, 480);
        assert!(
            wide_w <= 165 && (150..=165).contains(&wide_h),
            "wide square logo bounds unexpected: {wide_w}x{wide_h}"
        );

        title.logo_frame.set_bounds(260, 115);
        let (_, compact_w, _, _) = title.logo_frame.measure(gtk::Orientation::Horizontal, -1);
        let (_, compact_h, _, _) = title.logo_frame.measure(gtk::Orientation::Vertical, 360);
        assert!(
            compact_w <= 115 && (100..=115).contains(&compact_h),
            "compact square logo bounds unexpected: {compact_w}x{compact_h}"
        );
    }

    fn settle() {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn editorial_page_anchors_short_content_on_tall_screens_and_compacts_wide_short_viewports() {
        adw::init().unwrap();
        let hero = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let title = HeroTitle::new();
        title.set_text("The Gorge");
        let square = glib::Bytes::from_owned([255u8; 500 * 500 * 4].to_vec());
        let tex = gtk::gdk::MemoryTexture::new(
            500,
            500,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &square,
            500 * 4,
        );
        title.logo.picture.set_paintable(Some(&tex));
        hero.append(&title.widget);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let filler = gtk::Box::new(gtk::Orientation::Vertical, 0);
        filler.set_size_request(-1, 320);
        body.append(&filler);

        let page = MediaPage::new(&hero, &body);
        title.bind_responsive(&page);

        let window = gtk::Window::builder()
            .default_width(2560)
            .default_height(1440)
            .child(&page.widget)
            .build();
        window.present();
        settle();
        window.allocate(2560, 1440, -1, None);
        page.widget.allocate(2560, 1440, -1, None);
        settle();

        assert!(
            !page.widget.has_css_class("short-viewport"),
            "1440p viewport must not activate short-viewport density"
        );
        let body_bounds = body.compute_bounds(&page.widget).unwrap();
        let bottom_gap = 1440.0 - (body_bounds.y() + body_bounds.height());
        assert!(
            (24.0..=80.0).contains(&bottom_gap),
            "short movie content left excessive bottom gap on 1440p: gap={bottom_gap}, bounds={body_bounds:?}"
        );

        // Scrolling content on a wide-but-short tiled window (1920x620) must
        // collapse top_spacer to its compact minimum so the hero stays above
        // the fold while keeping logo height capped.
        window.close();
        let short_hero = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let short_title = HeroTitle::new();
        short_title.set_text("The Gorge");
        short_title.logo.picture.set_paintable(Some(&tex));
        short_hero.append(&short_title.widget);

        let short_body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let tall_filler = gtk::Box::new(gtk::Orientation::Vertical, 0);
        tall_filler.set_size_request(-1, 640);
        short_body.append(&tall_filler);

        let short_page = MediaPage::new(&short_hero, &short_body);
        short_title.bind_responsive(&short_page);

        let short_window = gtk::Window::builder()
            .default_width(1920)
            .default_height(620)
            .child(&short_page.widget)
            .build();
        short_window.present();
        settle();
        short_window.allocate(1920, 620, -1, None);
        short_page.widget.allocate(1920, 620, -1, None);
        settle();

        assert!(
            short_page.widget.has_css_class("short-viewport"),
            "1920x620 wide-short viewport must activate short-viewport density"
        );
        let (_, short_logo_h, _, _) = short_title
            .logo_frame
            .measure(gtk::Orientation::Vertical, 480);
        assert!(
            short_logo_h <= 96,
            "wide-short logo must cap height at <= 96px, got {short_logo_h}"
        );
        let hero_bounds = short_hero.compute_bounds(&short_page.widget).unwrap();
        assert!(
            hero_bounds.y() <= 92.0,
            "wide-short scrolling hero top offset too large: {hero_bounds:?}"
        );
        short_window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn editorial_canvas_skips_offscreen_scroll_redraws() {
        adw::init().unwrap();
        let picture = gtk::Picture::new();
        let bytes = glib::Bytes::from_owned([42u8, 64, 118, 255].repeat(320 * 180));
        let tex = gtk::gdk::MemoryTexture::new(
            320,
            180,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            320 * 4,
        );
        picture.set_paintable(Some(&tex));
        let canvas = EditorialCanvas::new(&picture, true);
        let window = gtk::Window::builder()
            .default_width(1280)
            .default_height(800)
            .child(&canvas)
            .build();
        window.present();
        settle();
        canvas.allocate(1280, 800, -1, None);
        settle();

        canvas.set_scroll_offset(200.0);
        canvas.set_scroll_offset(400.0);
        assert_eq!(canvas.scroll_redraw_count(), 2);
        canvas.set_scroll_offset(2000.0);
        for i in 1..=200 {
            canvas.set_scroll_offset(2000.0 + i as f64 * 12.0);
        }
        assert_eq!(canvas.scroll_redraw_count(), 3);
        canvas.set_scroll_offset(500.0);
        assert_eq!(canvas.scroll_redraw_count(), 4);
        window.close();
    }
}
