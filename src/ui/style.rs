use std::cell::Cell;
use std::sync::OnceLock;

use adw::gtk;
use adw::gtk::prelude::*;

use crate::ui::palette::CanvasPalette;

const APP_CSS: &str = "\
/* =========================================================================
 * Clean Canvas UI (default)
 * ========================================================================= */
.media-card-frame {
  outline: 1px solid color-mix(in srgb, var(--window-fg-color) 10%, transparent);
  outline-offset: 0;
}
.media-card-image-button {
  min-width: 0;
  min-height: 0;
  padding: 0;
  border: 0;
  border-radius: 10px;
  background: transparent;
  box-shadow: none;
  transition: box-shadow 150ms ease;
}
.media-card-image-button:hover,
.media-card-image-button:active {
  background: transparent;
}
.media-card-image-button:hover,
.media-card-image-button:focus-visible {
  box-shadow: 0 4px 14px alpha(black, 0.24);
}
.media-card-hover-shade { background-color: alpha(black, 0.48); }
.media-card-play {
  min-width: 48px;
  min-height: 48px;
  border-radius: 999px;
  background: alpha(black, 0.55);
  color: #ffffff;
}
.media-card-title { padding: 0; border: 0; background: transparent; box-shadow: none; }
.media-card-title:hover, .media-card-title:active, .media-card-title:checked { background: transparent; box-shadow: none; }
.media-card-subtitle {
  font-size: 0.85em;
  color: color-mix(in srgb, var(--window-fg-color) 62%, transparent);
}
.card-grid { background: transparent; }
.card-grid > child { padding: 8px; background: transparent; border-radius: 0; outline: none; }
.card-grid > child:hover, .card-grid > child:focus, .card-grid > child:active, .card-grid > child:selected { background: transparent; }
.card-grid.card-grid-editorial { margin-left: -8px; margin-right: -8px; }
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
.watched-indicator { min-width: 14px; min-height: 14px; border: 1.5px solid rgba(0, 0, 0, 0.55); border-radius: 999px; background: var(--accent-bg-color); }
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

/* Breadcrumb, kicker & typography */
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
.episode-list { background: transparent; transition: opacity 120ms ease; }
.episode-list > child { padding: 0; background: transparent; border-radius: 0; outline: none; }
.episode-list > child:hover, .episode-list > child:focus, .episode-list > child:active, .episode-list > child:selected { background: transparent; }
.episode-list .episode-row { padding: 4px 0; border-radius: 12px; background: transparent; border-bottom: 1px solid color-mix(in srgb, var(--window-fg-color) 7%, transparent); transition: background 140ms ease; }
.episode-list > child:last-child .episode-row { border-bottom: 0; }
.episode-list .episode-row:hover { background: color-mix(in srgb, var(--window-fg-color) 5%, transparent); }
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

/* =========================================================================
 * Editorial Backdrop UI (opt-in via Preferences -> Appearance)
 * ========================================================================= */
.app-chrome-bars .app-floating-header {
  background: transparent;
  box-shadow: none;
  border: none;
}
.app-chrome-bars.chrome-dark .app-floating-header,
.app-chrome-bars.chrome-dark .app-floating-header button,
.app-chrome-bars.chrome-dark .app-floating-header menubutton > button {
  color: rgba(255, 255, 255, 0.94);
}
.app-chrome-bars.chrome-light .app-floating-header,
.app-chrome-bars.chrome-light .app-floating-header button,
.app-chrome-bars.chrome-light .app-floating-header menubutton > button {
  color: #131518;
}

/* Bottom bar tinted smoothly to match the active page's adaptive canvas color */
.app-chrome-bars .app-bottom-bar,
.app-chrome-bars .app-bottom-bar > revealer > actionbar,
.app-chrome-bars .app-bottom-bar > revealer > actionbar > revealer > box {
  background: var(--chrome-bg, var(--headerbar-bg-color));
  color: var(--chrome-fg, var(--window-fg-color));
  box-shadow: none;
}
.app-chrome-bars .app-bottom-bar > revealer > actionbar {
  border-top: 1px solid var(--chrome-rule, color-mix(in srgb, var(--window-fg-color) 10%, transparent));
}
.app-chrome-bars .app-bottom-bar button {
  color: var(--chrome-fg-muted, var(--window-fg-color));
}
.app-chrome-bars .app-bottom-bar button:checked {
  color: var(--chrome-fg, var(--window-fg-color));
}

/* Adaptive editorial canvas tokens (auto-polarity from backdrop palette) */
.editorial-page {
  --canvas-fg: var(--window-fg-color);
  --canvas-fg-muted: color-mix(in srgb, var(--window-fg-color) 66%, transparent);
  --canvas-fg-subtle: color-mix(in srgb, var(--window-fg-color) 52%, transparent);
  --canvas-rule: color-mix(in srgb, var(--window-fg-color) 16%, transparent);
  --canvas-rule-strong: color-mix(in srgb, var(--window-fg-color) 76%, transparent);
  --canvas-pill-bg: var(--window-fg-color);
  --canvas-pill-fg: var(--window-bg-color);
  --canvas-glass: color-mix(in srgb, var(--window-fg-color) 11%, transparent);
  --canvas-glass-hover: color-mix(in srgb, var(--window-fg-color) 20%, transparent);
}
.editorial-page.canvas-dark {
  --canvas-fg: #ffffff;
  --canvas-fg-muted: rgba(255, 255, 255, 0.74);
  --canvas-fg-subtle: rgba(255, 255, 255, 0.56);
  --canvas-rule: rgba(255, 255, 255, 0.20);
  --canvas-rule-strong: rgba(255, 255, 255, 0.86);
  --canvas-pill-bg: #ffffff;
  --canvas-pill-fg: #121418;
  --canvas-glass: rgba(255, 255, 255, 0.16);
  --canvas-glass-hover: rgba(255, 255, 255, 0.28);
  color: #ffffff;
}
.editorial-page.canvas-light {
  --canvas-fg: #131518;
  --canvas-fg-muted: rgba(19, 21, 24, 0.66);
  --canvas-fg-subtle: rgba(19, 21, 24, 0.50);
  --canvas-rule: rgba(19, 21, 24, 0.18);
  --canvas-rule-strong: rgba(19, 21, 24, 0.84);
  --canvas-pill-bg: #131518;
  --canvas-pill-fg: #ffffff;
  --canvas-glass: rgba(19, 21, 24, 0.10);
  --canvas-glass-hover: rgba(19, 21, 24, 0.18);
  color: #131518;
}

/* Full-bleed hero overlay */
.editorial-hero {
  background: transparent;
  padding: 0 0 32px 0;
}
.editorial-hero.compact {
  padding: 0 0 22px 0;
}
.editorial-page.short-viewport .editorial-hero {
  padding: 0 0 18px 0;
}
.editorial-kicker {
  font-size: 0.76em;
  font-weight: 700;
  letter-spacing: 0.11em;
  color: var(--canvas-fg-muted);
}
.editorial-display-title {
  font-size: 2.55em;
  font-weight: 800;
  letter-spacing: -0.025em;
  line-height: 1.08;
  color: var(--canvas-fg);
}
.editorial-hero.compact .editorial-display-title {
  font-size: 1.92em;
}
.editorial-page.short-viewport .editorial-display-title {
  font-size: 2.05em;
}
.editorial-subtitle {
  font-size: 0.94em;
  font-weight: 500;
  color: var(--canvas-fg-muted);
}
.editorial-breadcrumb {
  padding: 3px 10px 3px 4px;
  margin-left: -6px;
  border-radius: 999px;
  background: transparent;
  color: var(--canvas-fg-muted);
  font-weight: 600;
  font-size: 0.9em;
  transition: background 140ms ease, color 140ms ease;
}
.editorial-breadcrumb:hover {
  background: var(--canvas-glass);
  color: var(--canvas-fg);
}

/* High-contrast editorial buttons */
.editorial-play-pill {
  background: var(--canvas-pill-bg);
  color: var(--canvas-pill-fg);
  border-radius: 999px;
  min-height: 44px;
  padding: 0 26px;
  font-weight: 700;
  font-size: 0.98em;
  box-shadow: 0 6px 20px rgba(0, 0, 0, 0.18);
  transition: opacity 140ms ease, transform 120ms ease;
}
.editorial-play-pill label,
.editorial-play-pill image {
  color: var(--canvas-pill-fg);
}
.editorial-play-pill:hover {
  opacity: 0.90;
}
.editorial-play-pill:active {
  opacity: 0.82;
}
.editorial-glass-icon {
  background: var(--canvas-glass);
  color: var(--canvas-fg);
  border-radius: 999px;
  min-width: 44px;
  min-height: 44px;
  padding: 0;
  box-shadow: none;
  transition: background 140ms ease;
}
.editorial-glass-icon:hover {
  background: var(--canvas-glass-hover);
}
.editorial-glass-icon.editorial-watched-active {
  background: var(--canvas-pill-bg);
  color: var(--canvas-pill-fg);
}

/* Spec strip (2px bold top rule, 1px bottom rule, hairline vertical dividers) */
.editorial-spec-strip {
  border-top: 2px solid var(--canvas-rule-strong);
  border-bottom: 1px solid var(--canvas-rule);
  padding: 14px 0;
}
.editorial-page.short-viewport .editorial-spec-strip {
  padding: 10px 0;
}
.editorial-spec-cell {
  padding: 2px 24px 2px 0;
}
.editorial-spec-cell.with-divider {
  border-left: 1px solid var(--canvas-rule);
  padding-left: 20px;
}
.editorial-spec-strip.wrapped .editorial-spec-cell.with-divider {
  border-left: 0;
  padding-left: 0;
}
.editorial-spec-label {
  font-size: 0.70em;
  font-weight: 700;
  letter-spacing: 0.09em;
  color: var(--canvas-fg-subtle);
}
.editorial-spec-value {
  font-size: 1.05em;
  font-weight: 600;
  color: var(--canvas-fg);
}

/* Editorial sections */
.editorial-sections {
  background: transparent;
}
.editorial-band {
  padding: 24px 0;
  border-bottom: 1px solid var(--canvas-rule);
}
.editorial-page.short-viewport .editorial-band {
  padding: 16px 0;
}
.editorial-band:last-child {
  border-bottom: 0;
}
.editorial-rail-label {
  font-size: 0.72em;
  font-weight: 700;
  letter-spacing: 0.10em;
  color: var(--canvas-fg-subtle);
  padding-top: 4px;
}
.editorial-lead-copy {
  font-size: 1.22em;
  font-weight: 600;
  line-height: 1.44;
  letter-spacing: -0.01em;
  color: var(--canvas-fg);
}
.editorial-page.short-viewport .editorial-lead-copy {
  font-size: 1.06em;
  line-height: 1.38;
}
.editorial-tags {
  font-size: 0.74em;
  font-weight: 700;
  letter-spacing: 0.11em;
  color: var(--canvas-fg-subtle);
  margin-top: 14px;
}

/* Unboxed Play Settings / Tracks rows */
.editorial-setting-row {
  padding: 10px 0;
  border-bottom: 1px solid var(--canvas-rule);
}
.editorial-page.short-viewport .editorial-setting-row {
  padding: 7px 0;
}
.editorial-setting-row:last-child {
  border-bottom: 0;
}
.editorial-setting-title {
  font-size: 0.96em;
  font-weight: 600;
  color: var(--canvas-fg);
}
.editorial-setting-subtitle {
  font-size: 0.84em;
  color: var(--canvas-fg-muted);
}
.editorial-dropdown > button {
  background: var(--canvas-glass);
  color: var(--canvas-fg);
  border: 1px solid var(--canvas-rule);
  border-radius: 8px;
  min-height: 36px;
  padding: 0 12px;
  box-shadow: none;
}
.editorial-dropdown > button label,
.editorial-dropdown > button image,
.editorial-dropdown-label {
  color: var(--canvas-fg);
}
.editorial-dropdown > button:hover {
  background: var(--canvas-glass-hover);
}

/* Editorial overrides for shared component classes */
.editorial-page .season-pill {
  color: var(--canvas-fg-muted);
  box-shadow: none;
}
.editorial-page .season-pill:hover {
  background: var(--canvas-glass);
  color: var(--canvas-fg);
}
.editorial-page .season-pill:checked {
  background: var(--canvas-pill-bg);
  color: var(--canvas-pill-fg);
}
.editorial-page .episode-list > child { padding: 2px 0; background: transparent; border-radius: 0; outline: none; }
.editorial-page .episode-list.two-columns { margin-left: -14px; margin-right: -14px; }
.editorial-page .episode-list.two-columns > child { padding: 2px 14px; }
.editorial-page .episode-list .episode-row { padding: 6px 0; border-radius: 12px; background: transparent; border-bottom: 1px solid var(--canvas-rule); transition: background 140ms ease; }
.editorial-page .episode-list > child:last-child .episode-row { border-bottom: 1px solid var(--canvas-rule); }
.editorial-page .episode-list .episode-row:hover { background: var(--canvas-glass); }
.editorial-page .episode-row-button {
  color: var(--canvas-fg);
}
.editorial-page .episode-row-watched {
  color: var(--canvas-fg-muted);
}
.editorial-page .episode-row-watched:hover {
  background: var(--canvas-glass-hover);
  color: var(--canvas-fg);
}
.editorial-page .episode-row-kicker {
  font-size: 0.74em;
  letter-spacing: 0.08em;
  color: var(--canvas-fg-subtle);
}
.editorial-page .episode-row-title {
  color: var(--canvas-fg);
}
.editorial-page .episode-row-meta {
  font-size: 0.86em;
  color: var(--canvas-fg-muted);
}
.editorial-page .series-episode-overview {
  font-size: 0.90em;
  color: var(--canvas-fg-muted);
}
.editorial-page .media-card-frame {
  border-radius: 12px;
  outline: 1px solid var(--canvas-rule);
  outline-offset: 0;
}
.editorial-page .media-card-image-button {
  border-radius: 12px;
}
.editorial-page .media-card-image-button:hover,
.editorial-page .media-card-image-button:focus-visible {
  box-shadow: 0 8px 22px rgba(0, 0, 0, 0.30);
}
.editorial-page .media-card-hover-shade {
  background-color: rgba(0, 0, 0, 0.44);
}
.editorial-page .media-card-play {
  background: #ffffff;
  color: #121418;
}
.editorial-page .media-card-title {
  font-weight: 600;
  font-size: 0.94em;
  color: var(--canvas-fg);
}
.editorial-page .media-card-subtitle {
  font-size: 0.82em;
  color: var(--canvas-fg-muted);
}
.editorial-page .current-episode-card .media-card-frame {
  outline: 2px solid var(--canvas-rule-strong);
  outline-offset: 2px;
}
.editorial-page .current-episode-card .media-card-title {
  color: var(--canvas-fg);
  font-weight: 800;
}
.editorial-page .trickplay-tile {
  outline: 1px solid var(--canvas-rule);
  outline-offset: 0;
}

/* Home shelves & editorial utility classes */
.shelf-heading {
  font-size: 1.32em;
  font-weight: 700;
  letter-spacing: -0.015em;
  color: var(--canvas-fg);
}
.shelf-nav-btn {
  background: var(--canvas-glass);
  color: var(--canvas-fg);
  border-radius: 999px;
}
.shelf-nav-btn:hover {
  background: var(--canvas-glass-hover);
}
.editorial-dim-text {
  color: var(--canvas-fg-muted);
}
.library-count-badge {
  font-size: 0.95em;
  font-weight: 500;
  color: color-mix(in srgb, var(--window-fg-color) 52%, transparent);
}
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

type ChromePaletteKey = (u8, u8, u8, bool);

fn palette_key(p: CanvasPalette) -> ChromePaletteKey {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    (ch(p.r), ch(p.g), ch(p.b), p.is_light)
}

thread_local! {
    static CHROME_PROVIDER: OnceLock<gtk::CssProvider> = const { OnceLock::new() };
    static LAST_CHROME_PALETTE: Cell<Option<ChromePaletteKey>> = const { Cell::new(None) };
    #[cfg(test)]
    static CHROME_CSS_LOAD_COUNT: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn set_css_class(widget: &impl IsA<gtk::Widget>, class: &str, active: bool) {
    if active {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

/// Tint the bottom navigation bar and sync top-bar foreground polarity to
/// match the currently visible editorial page's adaptive canvas color.
pub fn set_chrome_palette(toolbar: &adw::ToolbarView, palette: Option<CanvasPalette>) {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    set_css_class(toolbar, "chrome-light", palette.is_some_and(|p| p.is_light));
    set_css_class(toolbar, "chrome-dark", palette.is_some_and(|p| !p.is_light));

    let next_key = palette.map(palette_key);
    if LAST_CHROME_PALETTE.with(Cell::get) == next_key {
        return;
    }
    LAST_CHROME_PALETTE.with(|cell| cell.set(next_key));

    CHROME_PROVIDER.with(|cell| {
        let provider = cell.get_or_init(|| {
            let p = gtk::CssProvider::new();
            gtk::style_context_add_provider_for_display(
                &display,
                &p,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
            p
        });
        match next_key {
            Some((r, g, b, is_light)) => {
                let (fg, fg_muted, rule) = if is_light {
                    ("#131518", "rgba(19, 21, 24, 0.68)", "rgba(19, 21, 24, 0.14)")
                } else {
                    ("#ffffff", "rgba(255, 255, 255, 0.72)", "rgba(255, 255, 255, 0.14)")
                };
                provider.load_from_string(&format!(
                    ".app-chrome-bars {{ --chrome-bg: rgb({r}, {g}, {b}); --chrome-fg: {fg}; --chrome-fg-muted: {fg_muted}; --chrome-rule: {rule}; }}"
                ));
            }
            None => provider.load_from_string(""),
        }
        #[cfg(test)]
        CHROME_CSS_LOAD_COUNT.with(|c| c.set(c.get() + 1));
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

    #[test]
    #[ignore = "requires a GTK display"]
    fn set_chrome_palette_memoizes_unchanged_palettes() {
        adw::init().unwrap();
        let (toolbar, other) = (adw::ToolbarView::new(), adw::ToolbarView::new());
        let loads = || CHROME_CSS_LOAD_COUNT.with(Cell::get);
        let before = loads();
        let dark = CanvasPalette {
            r: 0.14,
            g: 0.18,
            b: 0.24,
            is_light: false,
        };
        let light = CanvasPalette {
            r: 0.88,
            g: 0.89,
            b: 0.90,
            is_light: true,
        };

        for _ in 0..50 {
            set_chrome_palette(&toolbar, None);
        }
        assert_eq!(loads(), before);
        for _ in 0..50 {
            set_chrome_palette(&toolbar, Some(dark));
        }
        set_chrome_palette(&other, Some(dark));
        assert_eq!(loads(), before + 1);
        assert!(toolbar.has_css_class("chrome-dark") && other.has_css_class("chrome-dark"));

        set_chrome_palette(&toolbar, Some(light));
        set_chrome_palette(&toolbar, Some(light));
        assert_eq!(loads(), before + 2);
        assert!(toolbar.has_css_class("chrome-light"));

        set_chrome_palette(&toolbar, None);
        set_chrome_palette(&toolbar, None);
        assert_eq!(loads(), before + 3);
        assert!(!toolbar.has_css_class("chrome-light") && !toolbar.has_css_class("chrome-dark"));
    }
}
