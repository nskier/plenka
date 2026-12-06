use std::sync::OnceLock;

use adw::gtk;

const APP_CSS: &str = "\
.media-card-frame { border-radius: 8px; }
.media-card-image { border-radius: 8px; }
.media-card-image-button { padding: 0; border: 0; border-radius: 8px; }
.media-card-hover-shade { background-color: alpha(black, 0.52); opacity: 0; }
.media-card-image-button:hover .media-card-hover-shade { opacity: 1; }
.media-card-play { opacity: 0; min-width: 48px; min-height: 48px; padding: 12px; }
.media-card-image-button:hover .media-card-play,
.media-card-image-button:focus-within .media-card-play { opacity: 1; }
.media-card-title { padding: 0; border: 0; background: transparent; box-shadow: none; }
.media-card-title:hover, .media-card-title:active, .media-card-title:checked { background: transparent; box-shadow: none; }
.media-card-subtitle { font-size: 0.85em; }
.media-card-progress { min-height: 8px; border-radius: 0 0 8px 8px; }
.media-card-progress trough { min-height: 8px; border-radius: 0 0 8px 8px; }
.media-card-progress progress { min-height: 8px; border-radius: 0 0 0 8px; }
.series-episode-overview { font-size: 0.9em; }
.media-image-frame { border-radius: 8px; }
.watched-indicator { min-width: 14px; min-height: 14px; border: 1px solid alpha(black, 0.65); border-radius: 999px; background: var(--accent-bg-color); box-shadow: 0 1px 3px alpha(black, 0.45); }
.watched-indicator.season-watched-indicator { min-width: 10px; min-height: 10px; border: 0; box-shadow: none; }
.media-page-background { color: @window_bg_color; }
.media-page-scroll, .media-page-scroll > viewport { background: transparent; }
.media-page-lead { background: alpha(@window_bg_color, 0.82); border-radius: 12px; padding: 20px; }
.media-page-sections { background: alpha(@window_bg_color, 0.97); border-radius: 12px; padding: 20px; }
.media-page-lead.compact, .media-page-sections.compact { padding: 12px; }
.media-page-artwork { border-radius: 8px; background: alpha(@window_fg_color, 0.06); }
.media-page-title { padding: 0; border: 0; background: transparent; box-shadow: none; }
.preference-drag-preview { background-color: rgba(0, 0, 0, 0.25); border-radius: 8px; }
.current-episode-card { border-radius: 10px; outline: 2px solid var(--accent-bg-color); outline-offset: 2px; }
";

/// Register the application's shared CSS provider once for the default display.
pub fn ensure_registered() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(APP_CSS);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    });
}
