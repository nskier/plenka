# Media page layout

## Intent

Series, seasons, movies and episodes share one page structure beneath the fixed
application toolbar. Titles, metadata, playback controls, description and media
sections occupy ordinary, natural-height layout. Movie artwork stays portrait;
episode artwork stays landscape. Controls wrap and artwork shrinks in compact
viewports. There is one vertical page scroller.

Artwork supplies visual context without reserving a hero-sized empty area.
Backdrop loading, failure, replacement and resizing cannot change foreground
positions or the scroll extent. Its source top maps to page y=0 and its width
scales uniformly. Narrow, strong side fades weaken with remaining side space and
reach zero when the image fills the viewport.

## Shared interface

```rust
let page = MediaPage::new(&heading, &sections, PageLayout::Text);
let load = page.begin(&api, item_id);
// Apply returned metadata only while load.is_current(&api).
page.set_item(&api, &item);
outer.append(&page.widget);
```

Illustrated pages pass their existing artwork stack in `PageLayout::Illustrated`.
The shared owner supplies gutters, column width, responsive heading arrangement,
scrolling and decoration. Views retain metadata population and action callbacks.
Ratio-based foreground artwork measures independently of loaded texture size.

## Synthesis decision

Two independent designs considered fixed viewport context and a scrolling intro.
The fixed viewport design is the base because it separates decoration completely
from document height and uses the existing page boundary below the toolbar. The
independent judge scored it 21/25 versus 19/25. The foreground-only ratio sizing
contract from the scrolling-intro design is retained. Full-session metadata
request orchestration is outside this layout interface; converted loads receive
generation guards, and image requests/cache/rendering share an immutable session.

The rejected shape reserves image-sized intro height or clips the backdrop to a
text-only heading, producing empty space or a shallow artwork strip. Independent
per-view clamps, backdrop callbacks and fixed hero heights are also rejected.

## Verification contract

- Real toolbar/page boundary, unchanged foreground bounds and scroll extent with
  missing, delayed and loaded decoration.
- Loaded source top/left/right color markers at narrow and wide sizes, with no
  distortion, vertical centering, header overlap or horizontal overflow.
- Portrait movie and landscape episode artwork in both layout modes, including
  widths smaller than the preferred artwork size.
- Progressive side fades while image width remains clamped, reduced-motion
  behavior, and unchanged native accent/watched markers.
- Superseded item/account image work cannot repaint the new page or mix cache
  identities.
