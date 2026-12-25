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
use crate::ui::virtual_list::HeaderListScrollable;

pub enum PageLayout {
    Text,
    Illustrated(gtk::Stack),
}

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
    small_breakpoint: adw::Breakpoint,
    state: Rc<PageState>,
}

/// Build clean typographic metadata items for media page heroes without heavy boxes.
pub fn meta_chip(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("media-meta-text");
    label.add_css_class("numeric");
    label
}

pub fn meta_chip_rating(rating: f64) -> gtk::Label {
    let label = gtk::Label::new(Some(&format!("★ {rating:.1}")));
    label.add_css_class("media-meta-rating");
    label.add_css_class("numeric");
    label
}

pub fn meta_chip_badge(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("media-meta-badge");
    label.add_css_class("numeric");
    label
}

pub fn meta_chip_accent(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("media-meta-accent");
    label.add_css_class("numeric");
    label
}

pub fn meta_separator() -> gtk::Label {
    let label = gtk::Label::new(Some("·"));
    label.add_css_class("media-meta-text");
    label
}

struct PageState {
    background: PageBackground,
    image: AsyncImage,
    epoch: Arc<AtomicU64>,
    identity: RefCell<Option<(u64, String)>>,
    source: RefCell<Option<(String, Option<String>)>>,
}

impl Drop for PageState {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }
}

impl MediaPage {
    pub fn new(heading: &gtk::Box, body: &gtk::Box, layout: PageLayout) -> Self {
        Self::build(heading, body, None::<&gtk::GridView>, layout)
    }

    pub fn new_with_virtual_list(
        heading: &gtk::Box,
        body: &gtk::Box,
        list: &(impl IsA<gtk::Widget> + IsA<gtk::Scrollable>),
        layout: PageLayout,
    ) -> Self {
        Self::build(heading, body, Some(list), layout)
    }

    fn build(
        heading: &gtk::Box,
        body: &gtk::Box,
        list: Option<&(impl IsA<gtk::Widget> + IsA<gtk::Scrollable>)>,
        layout: PageLayout,
    ) -> Self {
        crate::ui::style::ensure_registered();
        heading.add_css_class("media-page-lead");
        heading.set_valign(gtk::Align::Start);
        body.add_css_class("media-page-sections");
        body.set_valign(gtk::Align::Start);
        let document = gtk::Box::new(gtk::Orientation::Vertical, 20);
        document.set_valign(gtk::Align::Start);
        document.set_margin_top(28);
        document.set_margin_start(20);
        document.set_margin_end(20);
        document.append(heading);
        document.append(body);

        let width = match &layout {
            PageLayout::Text => 920,
            PageLayout::Illustrated(_) => 1120,
        };
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_hexpand(true);
        scroll.set_vexpand(true);
        scroll.add_css_class("media-page-scroll");

        if let Some(list) = list {
            let container = HeaderListScrollable::new(&document, list);
            container.set_bottom_margin(40);
            let clamp = adw::ClampScrollable::new();
            clamp.set_maximum_size(width);
            clamp.set_tightening_threshold(width);
            clamp.set_child(Some(&container));
            scroll.set_child(Some(&clamp));
        } else {
            document.set_margin_bottom(40);
            let clamp = adw::Clamp::new();
            clamp.set_maximum_size(width);
            clamp.set_tightening_threshold(width);
            clamp.set_child(Some(&document));
            scroll.set_child(Some(&clamp));
        }

        let image = AsyncImage::new();
        let background = PageBackground::new(&image.picture);
        let layers = gtk::Overlay::new();
        layers.set_hexpand(true);
        layers.set_vexpand(true);
        layers.set_child(Some(&background));
        layers.add_overlay(&scroll);
        layers.set_measure_overlay(&scroll, true);
        layers.set_clip_overlay(&scroll, true);
        let widget = adw::BreakpointBin::new();
        widget.set_size_request(220, 1);
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        widget.set_child(Some(&layers));
        let illustrated_artwork = match layout {
            PageLayout::Illustrated(artwork) => Some(artwork),
            PageLayout::Text => None,
        };
        if let Some(artwork) = &illustrated_artwork {
            let compact =
                adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 760px").unwrap());
            compact.add_setter(
                heading,
                "orientation",
                Some(&gtk::Orientation::Vertical.to_value()),
            );
            compact.add_setter(heading, "spacing", Some(&18i32.to_value()));
            compact.add_setter(artwork, "visible-child-name", Some(&"narrow".to_value()));
            widget.add_breakpoint(compact);
        }
        let small =
            adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 600px").unwrap());
        small.add_setter(&document, "margin-start", Some(&10i32.to_value()));
        small.add_setter(&document, "margin-end", Some(&10i32.to_value()));
        small.add_setter(&document, "margin-top", Some(&14i32.to_value()));
        small.add_setter(
            heading,
            "css-classes",
            Some(&["media-page-lead", "compact"].to_value()),
        );
        small.add_setter(
            body,
            "css-classes",
            Some(&["media-page-sections", "compact"].to_value()),
        );
        if let Some(artwork) = &illustrated_artwork {
            small.add_setter(
                heading,
                "orientation",
                Some(&gtk::Orientation::Vertical.to_value()),
            );
            small.add_setter(heading, "spacing", Some(&16i32.to_value()));
            small.add_setter(artwork, "visible-child-name", Some(&"narrow".to_value()));
        }
        widget.add_breakpoint(small.clone());
        Self {
            widget,
            scroll,
            small_breakpoint: small,
            state: Rc::new(PageState {
                background,
                image,
                epoch: Arc::new(AtomicU64::new(0)),
                identity: RefCell::new(None),
                source: RefCell::new(None),
            }),
        }
    }

    pub fn connect_compact<F>(&self, on_change: F)
    where
        F: Fn(bool) + 'static,
    {
        let on_change = Rc::new(on_change);
        let on_apply = on_change.clone();
        self.small_breakpoint.connect_apply(move |_| on_apply(true));
        self.small_breakpoint
            .connect_unapply(move |_| on_change(false));
    }

    pub fn begin(&self, api: &Api, item_id: &str) -> PageLoad {
        let (_, session) = api.snapshot_with_generation();
        let identity = (session, item_id.to_string());
        if self.state.identity.borrow().as_ref() != Some(&identity) {
            self.state.image.clear();
            self.state.background.queue_draw();
            *self.state.source.borrow_mut() = None;
            *self.state.identity.borrow_mut() = Some(identity);
            self.scroll.vadjustment().set_value(0.0);
        }
        let epoch = self.state.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        PageLoad {
            epoch,
            session,
            current: self.state.epoch.clone(),
        }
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
        let source = backdrop_source(item);
        if *self.state.source.borrow() == source {
            return;
        }
        self.state.image.clear();
        if let Some((id, tag)) = &source {
            self.state
                .image
                .load_item_image(api, id, "Backdrop", tag.clone(), 1600);
        }
        *self.state.source.borrow_mut() = source;
    }
}

fn backdrop_source(item: &BaseItemDto) -> Option<(String, Option<String>)> {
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
    let id = item.series_id.as_ref().or(item.id.as_ref())?.clone();
    (!id.is_empty()).then_some((id, None))
}

mod background_imp {
    use super::*;
    #[derive(Default)]
    pub struct PageBackground {
        pub picture: OnceCell<gtk::Picture>,
        pub fade: Cell<f64>,
        pub reveal: Cell<f64>,
        pub animation: OnceCell<adw::TimedAnimation>,
        pub reveal_animation: OnceCell<adw::TimedAnimation>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PageBackground {
        const NAME: &'static str = "JellyfinMediaPageBackground";
        type Type = super::PageBackground;
        type ParentType = gtk::Widget;
    }
    impl ObjectImpl for PageBackground {}
    impl WidgetImpl for PageBackground {
        fn measure(&self, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            (0, 0, -1, -1)
        }
        fn size_allocate(&self, width: i32, _: i32, _: i32) {
            let target = (f64::from((width - 1800).max(0)) / 360.0).clamp(0.0, 1.0);
            if let Some(animation) = self.animation.get() {
                if (animation.value_to() - target).abs() > f64::EPSILON {
                    let from = animation.value();
                    animation.pause();
                    animation.set_value_from(from);
                    animation.set_value_to(target);
                    animation.play();
                }
            }
        }
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let (width, height) = (obj.width() as f32, obj.height() as f32);
            let color = obj.color();
            let bounds = gtk::graphene::Rect::new(0.0, 0.0, width, height);
            snapshot.append_color(&color, &bounds);
            let Some(paintable) = self.picture.get().and_then(|picture| picture.paintable()) else {
                return;
            };
            let (iw, ih) = (paintable.intrinsic_width(), paintable.intrinsic_height());
            if iw <= 0 || ih <= 0 || width <= 0.0 || height <= 0.0 {
                return;
            }
            let opacity = (0.40 * self.reveal.get() as f32).clamp(0.0, 0.40);
            if opacity <= 0.001 {
                return;
            }
            let image_width = width.min(1800.0);
            let image_height = image_width * ih as f32 / iw as f32;
            let x = (width - image_width) / 2.0;
            snapshot.push_clip(&bounds);
            snapshot.save();
            snapshot.translate(&gtk::graphene::Point::new(x, 0.0));
            snapshot.push_opacity(opacity as f64);
            paintable.snapshot(snapshot, image_width as f64, image_height as f64);
            snapshot.pop();
            snapshot.restore();

            let visible = image_height.min(height);
            let mut clear = color;
            clear.set_alpha(0.0);
            let mut mid = color;
            mid.set_alpha(0.76);
            let mut top_soft = color;
            top_soft.set_alpha(0.45);

            // Soft top veil so hero typography stays high-contrast without an outer box.
            let top_band = (visible * 0.24).min(110.0);
            snapshot.append_linear_gradient(
                &gtk::graphene::Rect::new(x, 0.0, image_width, top_band),
                &gtk::graphene::Point::new(x, 0.0),
                &gtk::graphene::Point::new(x, top_band),
                &[
                    gtk::gsk::ColorStop::new(0.0, top_soft),
                    gtk::gsk::ColorStop::new(1.0, clear),
                ],
            );

            // Smooth bottom dissolve into solid window background.
            let fade_start = visible * 0.18;
            snapshot.append_linear_gradient(
                &gtk::graphene::Rect::new(x, fade_start, image_width, visible - fade_start),
                &gtk::graphene::Point::new(x, fade_start),
                &gtk::graphene::Point::new(x, visible),
                &[
                    gtk::gsk::ColorStop::new(0.0, clear),
                    gtk::gsk::ColorStop::new(0.55, mid),
                    gtk::gsk::ColorStop::new(1.0, color),
                ],
            );

            let strength = (self.fade.get() as f32)
                .min(((width - image_width).max(0.0) / 360.0).clamp(0.0, 1.0));
            if strength > 0.0 {
                let band = (image_width * 0.08).min(120.0) * strength;
                let mut edge = color;
                edge.set_alpha(strength);
                for (start, end) in [(x, x + band), (x + image_width, x + image_width - band)] {
                    snapshot.append_linear_gradient(
                        &gtk::graphene::Rect::new(start.min(end), 0.0, band, visible),
                        &gtk::graphene::Point::new(start, 0.0),
                        &gtk::graphene::Point::new(end, 0.0),
                        &[
                            gtk::gsk::ColorStop::new(0.0, edge),
                            gtk::gsk::ColorStop::new(1.0, clear),
                        ],
                    );
                }
            }
            snapshot.pop();
        }
    }
}

glib::wrapper! {
    pub struct PageBackground(ObjectSubclass<background_imp::PageBackground>)
        @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl PageBackground {
    fn new(picture: &gtk::Picture) -> Self {
        let widget: Self = glib::Object::new();
        widget.add_css_class("media-page-background");
        widget.set_can_target(false);
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        widget.imp().picture.set(picture.clone()).unwrap();
        let weak = widget.downgrade();
        let target = adw::CallbackAnimationTarget::new(move |value| {
            if let Some(widget) = weak.upgrade() {
                widget.imp().fade.set(value);
                widget.queue_draw();
            }
        });
        let animation = adw::TimedAnimation::new(&widget, 0.0, 0.0, 140, target);
        animation.set_easing(adw::Easing::EaseOutCubic);
        widget.imp().animation.set(animation).unwrap();

        let weak = widget.downgrade();
        let reveal_target = adw::CallbackAnimationTarget::new(move |value| {
            if let Some(widget) = weak.upgrade() {
                widget.imp().reveal.set(value);
                widget.queue_draw();
            }
        });
        let reveal_animation = adw::TimedAnimation::new(&widget, 0.0, 1.0, 220, reveal_target);
        reveal_animation.set_easing(adw::Easing::EaseOutCubic);
        widget.imp().reveal_animation.set(reveal_animation).unwrap();

        let weak = widget.downgrade();
        picture.connect_paintable_notify(move |picture| {
            let Some(widget) = weak.upgrade() else {
                return;
            };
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
        widget
    }
}

mod artwork_imp {
    use super::*;
    pub struct ArtworkFrame {
        pub picture: OnceCell<gtk::Picture>,
        pub ratio: Cell<f64>,
        pub preferred_width: Cell<i32>,
        pub min_width: Cell<i32>,
    }
    impl Default for ArtworkFrame {
        fn default() -> Self {
            Self {
                picture: OnceCell::new(),
                ratio: Cell::new(2.0 / 3.0),
                preferred_width: Cell::new(240),
                min_width: Cell::new(0),
            }
        }
    }
    #[glib::object_subclass]
    impl ObjectSubclass for ArtworkFrame {
        const NAME: &'static str = "JellyfinMediaArtworkFrame";
        type Type = super::ArtworkFrame;
        type ParentType = gtk::Widget;
    }
    impl ObjectImpl for ArtworkFrame {
        fn dispose(&self) {
            if let Some(picture) = self.picture.get() {
                if picture.parent().is_some() {
                    picture.unparent();
                }
            }
        }
    }
    impl WidgetImpl for ArtworkFrame {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }
        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let preferred = self.preferred_width.get();
            let min_width = self.min_width.get().clamp(0, preferred);
            let ratio = self.ratio.get();
            if orientation == gtk::Orientation::Horizontal {
                (min_width, preferred, -1, -1)
            } else if for_size < 0 {
                let min_height = (min_width as f64 / ratio).round() as i32;
                let nat_height = (preferred as f64 / ratio).round() as i32;
                (min_height, nat_height, -1, -1)
            } else {
                let width = for_size.clamp(min_width, preferred);
                let height = (width as f64 / ratio).round() as i32;
                (height, height, -1, -1)
            }
        }
        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            self.picture
                .get()
                .unwrap()
                .allocate(width, height, -1, None);
        }
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let bounds =
                gtk::graphene::Rect::new(0.0, 0.0, obj.width() as f32, obj.height() as f32);
            snapshot.push_rounded_clip(&gtk::gsk::RoundedRect::from_rect(bounds, 12.0));
            obj.snapshot_child(self.picture.get().unwrap(), snapshot);
            snapshot.pop();
        }
    }
}

glib::wrapper! {
    pub struct ArtworkFrame(ObjectSubclass<artwork_imp::ArtworkFrame>)
        @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ArtworkFrame {
    pub fn new(picture: &gtk::Picture) -> Self {
        crate::ui::style::ensure_registered();
        let widget: Self = glib::Object::new();
        widget.add_css_class("media-page-artwork");
        widget.set_halign(gtk::Align::Start);
        widget.set_valign(gtk::Align::Start);
        widget.set_overflow(gtk::Overflow::Hidden);
        picture.set_content_fit(gtk::ContentFit::Cover);
        picture.set_parent(&widget);
        widget.imp().picture.set(picture.clone()).unwrap();
        widget
    }

    pub fn set_shape(&self, width: i32, ratio: f64) {
        self.imp().preferred_width.set(width.max(1));
        self.imp().ratio.set(if ratio.is_finite() && ratio > 0.0 {
            ratio
        } else {
            2.0 / 3.0
        });
        self.queue_resize();
    }

    pub fn set_min_width(&self, min_width: i32) {
        self.imp().min_width.set(min_width.max(0));
        self.queue_resize();
    }
}
