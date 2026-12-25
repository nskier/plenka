# Current Status

## Implemented

- **Browse & Navigation**: GTK4/libadwaita UI with login, LAN discovery, Quick Connect, search, home shelves, root libraries, folders/collections, series/seasons, details, preferences, and lazy poster cards.
- **Dual UI with Live Switching**:
  - **Clean Canvas** (default, `src/ui/clean/`): top ambient backdrop fade into `@window_bg_color`, poster/16:9 side-by-side detail/series heroes, centered `adw::Clamp` grids, and standard libadwaita chrome.
  - **Immersive layout** (opt-in via **Preferences → General → Appearance**, `src/ui/editorial/` + `src/ui/palette.rs`): full-bleed backdrops with seam-free edge dissolves, OKLab k-means++ adaptive canvas colors and WCAG AAA light/dark ink polarity, Clear Logos, Home Hero Spotlight, transparent floating top bar, palette-tinted bottom bar, bottom-anchored short pages, wide-but-short viewport adaptation, and live view/chrome switching without restart.
  - Flush bottom-edge progress bars and accent-tracking watched circles across both layouts.
- **Accounts & Credentials**: Multi-server and multi-account persistence, atomic `StoredConfig::save()`, persisted `device_id`, `0o700` `tokens/` directory, keyring + server/account-bound `0600` fallback storage with legacy migration, and root Back preserving saved credentials.
- **Session Isolation & Local-First SQLite Store**: Atomic `Api::snapshot_with_generation()` with 401 `AuthFailed` generation guards, generation-watched WebSocket sync (`src/api/websocket.rs`), cancellable session-tagged view loads (`ui::task`), off-thread image decoding (`ui::async_image`), and an account-scoped SQLite WAL + FTS5 metadata & blob-index store (`ui::cache`) with cross-view sharing (`Home`/`Library`/`Detail`/`Series`/`Season`), incremental `MinDateLastSaved` library sync, instant local FTS5 search merged with debounced `/Search/Hints`, delayed `mpv`-aware background catalog sync, and O(evicted) tracked LRU disk-cache eviction.
- **Playback & Trickplay**: Direct-to-`mpv` card playback (`TaskSlot` + pinned `(Session, generation)`), single-session `PlaybackManager`, direct play/remux/transcode negotiation, lazy background episode discovery and playlist negotiation, persistent mpv IPC (`ff-index` audio/subtitle resolution, stable dynamic playlist IDs), session-pinned FIFO progress reporting, deterministic shutdown/RAII cleanup, compact chapter-first/single-tile `DetailView` `Scenes`, and zero-startup single-tile-first Linux `memfd` double-buffered trickplay previews (`thumbfast.lua`) with account-scoped compressed tile disk caching.
- **Automated Tests**: Offline unit/contract tests across API, config, playback, IPC, trickplay, cache, search, task, media, palette, and scenes modules, plus opt-in Broadway GTK tests covering CSS parsing, live UI switching, cross-view SQLite caching/skip-rerender/instant FTS5 search, direct card playback, warm-cache `DetailView::load_and_play`, auth/navigation, card widths, flush progress bars, watched indicators, and both Clean Canvas and Immersive layouts.

## Known Gaps & Manual Verification Needed

- **Cache eviction**: Size-based only; cached files from removed/unused accounts remain on disk until evicted by size (though `CacheScope` prevents cross-account reads).
- **Desktop keyring durability**: Fallback persistence is tested automatically, but survival through a real desktop Secret Service keyring across system reboot is not verified automatically.
- **Real `mpv`/`uosc` & live server E2E**: Playback and trickplay tests use fake sockets and dummy processes. Real-server discovery, password/Quick Connect login, rapid account switching, watched-state sync, and live `mpv`/`uosc`/trickplay playback require manual verification.
- **Non-Linux trickplay**: `memfd` transport is Linux-only; non-Linux targets compile with a stub `TrickplayBuffers`.
