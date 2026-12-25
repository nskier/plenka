pub mod app;
pub mod async_image;
pub mod cache;
pub mod card;
pub mod clean;
pub mod detail;
pub mod editorial;
pub mod home;
pub mod library;
pub mod login;
pub mod media;
pub mod palette;
pub mod preferences;
pub mod search;
pub mod season;
pub mod series;
pub mod style;
pub mod task;

use std::rc::Rc;
use std::sync::OnceLock;

use adw::gio::prelude::*;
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

/// Reorder `items` to match the ID sequence in `order`, preserving the relative
/// order of any remaining items not listed in `order`.
pub fn order_by_saved<T>(
    mut items: Vec<T>,
    order: &[String],
    mut matches_id: impl FnMut(&T, &str) -> bool,
) -> Vec<T> {
    let mut ordered = Vec::with_capacity(items.len());
    for id in order {
        if let Some(index) = items.iter().position(|item| matches_id(item, id)) {
            ordered.push(items.remove(index));
        }
    }
    ordered.extend(items);
    ordered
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

/// Bounded Tokio worker count for desktop client networking and background I/O.
pub fn runtime_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 4)
}

/// A tokio runtime for all network work. GTK runs on the main thread, so
/// results are relayed back over channels.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(runtime_worker_threads())
            .enable_all()
            .build()
            .expect("building tokio runtime")
    })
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

#[cfg(test)]
mod tests {
    use super::{order_by_saved, runtime, runtime_worker_threads};

    #[test]
    fn order_by_saved_places_known_ids_first_and_preserves_unknown_tail() {
        let items = vec!["a", "b", "c", "d"];
        let order = vec!["c".to_string(), "missing".to_string(), "a".to_string()];
        let ordered = order_by_saved(items, &order, |item, id| *item == id);
        assert_eq!(ordered, vec!["c", "a", "b", "d"]);
    }

    #[test]
    fn runtime_worker_threads_are_bounded_for_desktop_clients() {
        let expected = runtime_worker_threads();
        assert!((2..=4).contains(&expected));
        assert_eq!(runtime().metrics().num_workers(), expected);
    }
}
