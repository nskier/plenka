# Media Pages & Dual UI

Agent reference for the browse and detail layouts (`Clean Canvas` default and opt-in `Immersive layout`).

## Layout Modes & Dispatch

- **Clean Canvas (default, `StoredConfig.immersive_ui == false`)**: lives in `src/ui/clean/` (`media_page.rs`, `home.rs`, `detail.rs`, `series.rs`, `season.rs`). Uses standard libadwaita chrome (`extend_content_to_top_edge = false`), centered `adw::Clamp` grids in `library`/`search`, centered card labels, a top ambient backdrop fade into `@window_bg_color`, and poster/16:9 artwork alongside metadata.
- **Immersive layout (opt-in, `StoredConfig.immersive_ui == true`)**: lives in `src/ui/editorial/` (`media_page.rs`, `home.rs`, `detail.rs`, `series.rs`, `season.rs`) + `src/ui/palette.rs`. Uses a transparent floating top bar (`extend_content_to_top_edge = true`), palette-tinted bottom `ViewSwitcherBar`, full-width `library`/`search` grids with `72px` top clearance, left-aligned card labels, Home Hero Spotlight (`MediaPage::new_showcase`), Clear Logos, spec strip, left-aligned `1080px` details column, full-width shelves, and a virtualized 2-column episode `gtk::GridView` at `>= 1520px`.
- **Facades & live switching**: `src/ui/{home,detail,series,season}.rs` are thin enum dispatchers delegating to `clean::*` or `editorial::*`. Toggling **Immersive layout** under **Preferences → General → Appearance** calls `App::set_immersive_ui()`, which persists `config.immersive_ui`, updates `card::set_editorial_mode()`, toggles toolbar/header/bottom-bar chrome, and rebuilds Home, Search, Libraries, and open navigation pages live without restarting.

## Clean Canvas (`src/ui/clean/media_page.rs`)

- Custom widgets: `JellyfinMediaPageBackground` (top ambient backdrop fading smoothly into `@window_bg_color`) and `JellyfinMediaArtworkFrame` (ratio-preserving artwork independent of raw texture dimensions: portrait for movies, 16:9 for episodes).
- Foreground layout stays inside `adw::Clamp` (`max 1220px`) with a compact breakpoint at `<= 760px`.
- Backdrop loading, replacement, or failure never shifts foreground geometry.

## Immersive Layout (`src/ui/editorial/media_page.rs` & `src/ui/palette.rs`)

### Adaptive Palette (`CanvasPalette`)

- `AsyncImage::load_item_image_with_palette` extracts `CanvasPalette` off the GLib main thread in `spawn_blocking` directly from decoded RGB/RGBA buffers (avoiding GPU→CPU readbacks) and stages it on `EditorialCanvas` before `set_paintable`. Direct texture assignments fall back to `CanvasPalette::extract_from_texture`, which unpacks only the ~640 sampled pixels from `gdk::Texture::download` native-endian premultiplied `CAIRO_FORMAT_ARGB32` (`u32::from_ne_bytes`) across the backdrop's dissolve perimeter (left 28% + bottom 32%) and runs deterministic OKLab k-means++ (`K = 4`).
- Dark canvases stay deep (`OKLab L ∈ 0.17..0.29`, yellow-green/olive chroma restrained) and calibrated for WCAG AAA (`>= 7.0:1`) white text; light polarity (`is_light = true`) activates only on genuinely high-key neutral snowy/white scenes (`avg_lum > 0.64`, `avg_chroma < 0.032`, `l_in > 0.74`).
- Polarity toggles `.canvas-dark` / `.canvas-light` on `.editorial-page` and notifies `App` to tint the bottom `ViewSwitcherBar` and top-bar ink via `style::set_chrome_palette` (deferred with `glib::idle_add_local_once` to avoid `RefCell` reentrancy).

### Backdrop Rendering (`JellyfinEditorialCanvas`)

- Top-anchors artwork (`draw_y = parallax_y`) so portraits and faces are never clipped at the top.
- `hero_height` scales to `90%` of viewport height (`320..=1360px`) on detail/series/season pages and `64%` (`280..=920px`) on Home showcase, with a height-aware floor for narrow screens.
- `max_full_bleed = (hero_height * aspect * 1.55).max(960.0)`: full-bleed on standard 16:9 / 16:10 / 21:9 displays (including `2560×1440`), automatically right-anchoring on super-ultrawide or wide-but-short windows (`2560×620`, `1920×600`) so backdrops dissolve cleanly on the left instead of zooming into the top strip.
- Edge fades are drawn **outside** `hero_clip` with integer-snapped `frame_x`/`frame_w` and opaque `alpha = 1.0` overlap (`frame_x - 4.0`, `visible_bottom + 2.0`) to prevent 1px GPU subpixel hairline seams. The top readability whisper spans the full `0..width`.

### Responsive Spacing & Clear Logos

- `top_spacer` (`vexpand = true` when `tall_hero && width > 720 && item_loaded`) absorbs excess vertical space on tall displays so short-content pages (movies, single-shelf episodes) anchor cleanly near the bottom (`40px` margin) with the backdrop unobstructed above; long scrolling pages collapse `top_spacer` to its height-scaled `min_top`.
- Viewports with `height <= 740px` toggle `.short-viewport`, compacting `min_top` down to `68px`, tightening hero/band padding, and capping `LogoFrame` (`JellyfinEditorialLogoFrame`) height to `96px` (`88px` when also compact).
- `BaseItemDto` parses `ParentLogoItemId` and `ParentLogoImageTag`; `HeroTitle` crossfades from bold display typography to a strictly height-and-width-bounded `LogoFrame`.

## CSS & Widget Guardrails

- **Scoped stylesheet (`src/ui/style.rs`)**: Clean Canvas rules are the unscoped base; all Immersive overrides are scoped under `.editorial-page` or `.app-chrome-bars` so neither mode bleeds into the other.
- **User-theme `row label` override**: desktop themes (`~/.config/gtk-4.0/gtk.css` at `PRIORITY_USER`) commonly style `row label` with `@view_fg_color`. Adaptive-polarity Immersive views avoid `gtk::DropDown`, `gtk::ListView`, and `gtk::ListBoxRow` (`row` CSS nodes), using `gtk::MenuButton` + `gtk::Popover` for track pickers and a virtualized `gtk::GridView` (`child` CSS nodes) + `.episode-row` `gtk::Box` for episodes.
- **Flush progress bars**: `.media-card-progress` (`trough` and `progress`) zeros margins, padding, borders, and inner corner radii without an inflated vertical `size_request`, relying on the parent `gtk::Overlay`'s `Overflow::Hidden` + `set_measure_overlay(false)` + `set_clip_overlay(true)` so the bar sits flush on the bottom pixel row.
