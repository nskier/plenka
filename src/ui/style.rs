use std::sync::OnceLock;

use adw::gtk;

const APP_CSS: &str = "\
.media-card-frame { border-radius: 10px; box-shadow: 0 2px 10px alpha(black, 0.20); }
.media-card-image { border-radius: 10px; }
.media-card-image-button { padding: 0; border: 0; border-radius: 10px; }
.media-card-hover-shade { background-color: alpha(black, 0.48); opacity: 0; transition: opacity 150ms ease; }
.media-card-image-button:hover .media-card-hover-shade { opacity: 1; }
.media-card-play { opacity: 0; min-width: 48px; min-height: 48px; padding: 12px; transition: opacity 150ms ease; }
.media-card-image-button:hover .media-card-play,
.media-card-image-button:focus-within .media-card-play { opacity: 1; }
.media-card-title { padding: 0; border: 0; background: transparent; box-shadow: none; }
.media-card-title:hover, .media-card-title:active, .media-card-title:checked { background: transparent; box-shadow: none; }
.media-card-subtitle { font-size: 0.85em; }
.media-card-progress {
  min-height: 5px;
  margin: 0;
  padding: 0;
  border: 0;
  border-radius: 0;
}
.media-card-progress trough {
  min-height: 5px;
  margin: 0;
  padding: 0;
  border: 0;
  border-radius: 0;
  background: rgba(0, 0, 0, 0.58);
}
.media-card-progress progress {
  min-height: 5px;
  margin: 0;
  padding: 0;
  border: 0;
  border-radius: 0;
  background: var(--accent-bg-color);
}
.series-episode-overview { font-size: 0.92em; }
.media-image-frame { border-radius: 10px; background: color-mix(in srgb, var(--window-fg-color) 7%, transparent); }
.watched-indicator { min-width: 14px; min-height: 14px; border: 1px solid alpha(black, 0.65); border-radius: 999px; background: var(--accent-bg-color); box-shadow: 0 1px 3px alpha(black, 0.45); }
.watched-indicator.season-watched-indicator { min-width: 8px; min-height: 8px; border: 1.5px solid var(--window-bg-color); box-shadow: none; }

/* Media page open canvas (no nested outer boxes) */
.media-page-background { color: var(--window-bg-color); }
.media-page-scroll, .media-page-scroll > viewport { background: transparent; }
.media-page-lead {
  background: transparent;
  padding: 8px 4px 12px 4px;
}
.media-page-sections {
  background: transparent;
  padding: 20px 4px 0 4px;
  border-top: 1px solid color-mix(in srgb, var(--window-fg-color) 9%, transparent);
}
.media-page-lead.compact { padding: 4px 0 8px 0; }
.media-page-sections.compact { padding: 14px 0 0 0; }
.media-page-artwork {
  border-radius: 12px;
  background: color-mix(in srgb, var(--window-fg-color) 7%, transparent);
  box-shadow: 0 10px 28px alpha(black, 0.30);
}
.media-page-title { padding: 0; border: 0; background: transparent; box-shadow: none; }
.media-page-title:hover, .media-page-title:active { background: transparent; box-shadow: none; }

/* Breadcrumb, kicker & editorial typography */
.media-breadcrumb {
  padding: 3px 8px 3px 2px;
  margin-left: -4px;
  border-radius: 8px;
  background: transparent;
  color: color-mix(in srgb, var(--window-fg-color) 70%, transparent);
  font-weight: 600;
  font-size: 0.92em;
  transition: background 140ms ease, color 140ms ease;
}
.media-breadcrumb:hover {
  background: color-mix(in srgb, var(--window-fg-color) 8%, transparent);
  color: var(--window-fg-color);
}
.media-kicker {
  font-size: 0.78em;
  font-weight: 700;
  letter-spacing: 0.08em;
  color: var(--accent-color);
}
.media-section-title {
  font-weight: 700;
  letter-spacing: -0.01em;
}
.media-overview {
  font-size: 0.98em;
  line-height: 1.52;
  color: color-mix(in srgb, var(--window-fg-color) 82%, transparent);
}

/* Clean typographic metadata + restrained accent tokens */
.media-meta-text {
  font-size: 0.92em;
  font-weight: 500;
  color: color-mix(in srgb, var(--window-fg-color) 66%, transparent);
}
.media-meta-rating {
  font-size: 0.92em;
  font-weight: 700;
  color: color-mix(in srgb, #f5c211 76%, var(--window-fg-color));
}
.media-meta-badge {
  padding: 1px 7px;
  border-radius: 5px;
  font-size: 0.76em;
  font-weight: 700;
  letter-spacing: 0.04em;
  background: color-mix(in srgb, var(--window-fg-color) 9%, transparent);
  color: color-mix(in srgb, var(--window-fg-color) 82%, transparent);
}
.media-meta-accent {
  font-size: 0.88em;
  font-weight: 600;
  color: var(--accent-color);
}

/* Detail actions & unboxed track selectors */
.media-action-secondary {
  min-height: 44px;
  padding: 0 18px;
  border-radius: 999px;
  font-weight: 600;
  background: color-mix(in srgb, var(--window-fg-color) 9%, transparent);
}
.media-action-secondary:hover {
  background: color-mix(in srgb, var(--window-fg-color) 15%, transparent);
}
.media-watched-active {
  background: color-mix(in srgb, var(--accent-bg-color) 18%, transparent);
  color: var(--accent-color);
}
.media-track-label {
  font-size: 0.78em;
  font-weight: 700;
  letter-spacing: 0.06em;
  color: color-mix(in srgb, var(--window-fg-color) 58%, transparent);
}

/* Minimal season tabs */
.season-pill {
  padding: 7px 18px;
  border-radius: 999px;
  font-weight: 600;
  background: transparent;
  color: color-mix(in srgb, var(--window-fg-color) 72%, transparent);
  transition: background 140ms ease, color 140ms ease;
}
.season-pill:hover {
  background: color-mix(in srgb, var(--window-fg-color) 8%, transparent);
  color: var(--window-fg-color);
}
.season-pill:checked {
  background: color-mix(in srgb, var(--accent-bg-color) 20%, transparent);
  color: var(--accent-color);
}

/* Clean borderless episode rows with hairline dividers and soft hover */
.episode-list {
  background: transparent;
}
.episode-list > row {
  padding: 4px 0;
  border-radius: 12px;
  background: transparent;
  border-bottom: 1px solid color-mix(in srgb, var(--window-fg-color) 7%, transparent);
  transition: background 140ms ease;
}
.episode-list > row:last-child {
  border-bottom: 0;
}
.episode-list > row:hover {
  background: color-mix(in srgb, var(--window-fg-color) 5%, transparent);
}
.episode-row-button {
  padding: 8px 10px;
  border: 0;
  border-radius: 12px;
  background: transparent;
  box-shadow: none;
}
.episode-row-button:hover, .episode-row-button:active {
  background: transparent;
  box-shadow: none;
}
.episode-row-watched {
  min-width: 38px;
  min-height: 38px;
  background: transparent;
}
.episode-row-watched:hover {
  background: color-mix(in srgb, var(--window-fg-color) 10%, transparent);
}
.episode-row-kicker {
  font-size: 0.78em;
  font-weight: 700;
  letter-spacing: 0.05em;
  color: var(--accent-color);
}
.episode-row-title {
  font-size: 1.04em;
  font-weight: 700;
}

/* Active episode accent ring on thumbnail (no outer box wrapper) */
.season-shelf-card {
  padding: 3px;
}
.current-episode-card .media-card-frame {
  outline: 2px solid var(--accent-bg-color);
  outline-offset: 2px;
}
.current-episode-card .media-card-title {
  color: var(--accent-color);
  font-weight: 700;
}
.trickplay-tile {
  border-radius: 10px;
  background: color-mix(in srgb, var(--window-fg-color) 6%, transparent);
}
.preference-drag-preview { background-color: rgba(0, 0, 0, 0.25); border-radius: 8px; }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    #[ignore = "requires a GTK display"]
    fn app_css_parses_without_errors() {
        adw::init().unwrap();
        let provider = gtk::CssProvider::new();
        let errors: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let errors_cb = errors.clone();
        provider.connect_parsing_error(move |_, section, err| {
            errors_cb
                .borrow_mut()
                .push(format!("{}: {}", section.to_str(), err.message()));
        });
        provider.load_from_string(APP_CSS);
        assert!(
            errors.borrow().is_empty(),
            "APP_CSS had GTK parsing errors: {:?}",
            errors.borrow()
        );
    }
}
