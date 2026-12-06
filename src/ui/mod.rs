pub mod app;
pub mod async_image;
pub mod card;
pub mod detail;
pub mod home;
pub mod library;
pub mod login;
pub mod media;
pub mod media_page;
pub mod preferences;
pub mod search;
pub mod season;
pub mod series;

use std::rc::Rc;
use std::sync::OnceLock;

use adw::gio;
use adw::gio::prelude::*;
use adw::glib;
use adw::gtk;
use adw::gtk::prelude::*;

use crate::api::models::BaseItemDto;

/// Shared item-navigation callback: (item_id, item_name, item_type).
pub type Navigate = Rc<dyn Fn(String, String, String)>;
pub type Play = Rc<dyn Fn(String, String, String)>;

pub fn set_play_button_content(button: &gtk::Button, text: &str) {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let icon = gtk::Image::from_icon_name("media-playback-start-symbolic");
    let label = gtk::Label::new(Some(text));
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_width_chars(1);
    label.set_max_width_chars(28);
    content.append(&icon);
    content.append(&label);
    button.set_child(Some(&content));
    button.set_width_request(-1);
    button.queue_resize();
}

/// Choose a stable symbolic icon from Jellyfin's library metadata.
pub fn library_icon(view: &BaseItemDto) -> &'static str {
    match view
        .collection_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "movies" => "video-x-generic-symbolic",
        "tvshows" => "tv-symbolic",
        "homevideos" | "musicvideos" | "trailers" => "video-x-generic-symbolic",
        "boxsets" | "collections" => "view-grid-symbolic",
        _ => "inode-directory-symbolic",
    }
}

/// Snapshot the current children of a widget as owned `gtk::Widget`s.
pub fn children(w: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> {
    let model = w.observe_children();
    let mut out = Vec::with_capacity(model.n_items() as usize);
    for i in 0..model.n_items() {
        if let Some(obj) = model.item(i) {
            if let Ok(widget) = obj.downcast::<gtk::Widget>() {
                out.push(widget);
            }
        }
    }
    out
}

/// A tokio runtime for all network work. GTK runs on the main thread, so
/// results are relayed back over channels.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("building tokio runtime")
    })
}

/// Spawn a future on the tokio runtime. Opposite side must relay results
/// back to the glib main loop via a channel.
pub fn spawn<F>(fut: F)
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(fut);
}

/// Run a blocking closure (for synchronous work like UDP discovery) on the
/// runtime's blocking pool.
pub fn spawn_blocking<F, R>(f: F)
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    runtime().spawn_blocking(f);
}

/// Render a toast on the given overlay from any thread-safe closure on the
/// main loop.
pub fn toast(overlay: &adw::ToastOverlay, msg: &str) {
    let t = adw::Toast::new(msg);
    overlay.add_toast(t);
}

pub fn glib_bytes(bytes: Vec<u8>) -> glib::Bytes {
    glib::Bytes::from(&bytes[..])
}

/// Template formatting for SSDP-adjacent user-facing strings (kept simple).
pub fn format_range<T: std::fmt::Display>(start: T, end: T) -> String {
    format!("{start}–{end}")
}

pub fn ticks_to_seconds(ticks: i64) -> f64 {
    ticks as f64 / 10_000_000.0
}

pub fn format_duration(ticks: Option<i64>) -> String {
    let Some(ticks) = ticks else {
        return String::new();
    };
    let total = (ticks / 10_000_000) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
