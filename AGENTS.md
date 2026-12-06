# AGENTS.md

## Product

`jellyfin-mpv` is a Rust 2021 GTK4/libadwaita Jellyfin video client. It browses
Jellyfin and starts the user's local `mpv` as a separate process. Respect the
user's `~/.config/mpv/`, including uosc; do not embed a player or override mpv
configuration, filters, cache, terminal, screenshots, or shaders.

Read `documentation/architecture.md` before cross-module work,
`documentation/status.md` before claiming an area is complete, and
`documentation/trickplay.md` before changing seek previews.

## Current State

Browse/login/search, scoped non-blocking caches, WebSocket-driven refresh,
external-mpv playback coordinated by `PlaybackManager`, persistent IPC,
session-pinned reporting, tracks, and Linux trickplay are implemented. Remaining
desktop-keyring durability and real server/mpv end-to-end testing gaps are listed
below; do not describe them as automated.

## Current Boundaries

- `src/ui/app.rs`: main-thread controller owning `Api`, `StoredConfig`, and
  `PlaybackManager`, login/main transition, tracked navigation stack,
  preferences, authenticated-view reset, WebSocket event handling, and
  playback shutdown on logout/disconnect/window destroy.
- `src/ui/*`: GTK views. `Navigate`/`Play` callbacks return actions to `App`.
- `src/ui/mod.rs`: process-wide Tokio runtime bridge (`runtime()`) and shared
  GTK helpers (`children()`, `order_by_saved()`).
- `src/ui/cache.rs`, `src/ui/style.rs`, `src/ui/task.rs`: scoped non-blocking
  disk cache (`CacheScope`, `spawn_blocking` I/O, debounced eviction), shared
  `OnceLock`-guarded CSS registration (`style::ensure_registered()`), and
  cancellable session-tagged view loads (`TaskSlot`, `TaskGroup`, `TaskGuard`).
- `src/api/*`: Jellyfin HTTP (`mod.rs`), explicit Serde DTOs (`models.rs`), LAN
  UDP discovery (`discovery.rs`), and generation-watched WebSocket sync
  (`websocket.rs`), with atomic `snapshot_with_generation()`, centralized
  authenticated HTTP/401 `AuthFailed`, and `sanitize_server_url_for`.
- `src/config.rs`: non-secret preferences, persisted generated `device_id`,
  atomic `StoredConfig::save()`, `0o700` `tokens/` dir + keyring/`0600`
  fallback token persistence, and debounced `enforce_cache_limit`.
- `src/playback/*`: modularized into `negotiate.rs`, `manager.rs`
  (`PlaybackManager`), `process.rs` (`PlaybackResources` RAII cleanup),
  `report.rs` (session-pinned FIFO `SessionReporter` + `report_loop`),
  `trickplay.rs` (mosaic windowing + Linux `memfd` double buffering), and
  `ipc.rs` (persistent mpv IPC connection).

`App` owns the current `Api`, `StoredConfig`, and `PlaybackManager` on the GTK
thread. `Api::set_session()` increments its generation. Use immutable `Session`
snapshots and generation checks (`TaskSlot`/`TaskGuard` in views, pinned
`(Session, generation)` in playback) so old work never mutates a new session.

## Known Gaps

- Backdrop rebuilding has not started; series/season/detail pages remain a
  no-backdrop foreground baseline.
- Automated tests cover API/config/playback/IPC/trickplay/UI-cache/task
  contracts (with fake sockets/processes) and 6 opt-in Broadway GTK tests, but
  real `mpv`/`uosc` process lifecycle, real desktop keyring durability across
  restart, and real-server discovery/Quick Connect/playback still require manual
  end-to-end checks.
- Trickplay `memfd` transport is Linux-only (non-Linux platforms compile with a
  stub `TrickplayBuffers`).

## Protocol And Security

- Authenticate with `Authorization: MediaBrowser Client="jellyfin-mpv",
  Device=..., DeviceId=..., Version=..., Token=...`. Never put tokens in URLs
  or logs.
- Jellyfin DTOs normally use `#[serde(rename_all = "PascalCase")]`; map
  exceptions explicitly, especially `Type` and `ServerName`.
- Validate required authentication IDs/tokens. Discovery responses are JSON.
- Keep preferences separate from credentials. Token storage is keyring first,
  then a server/account-bound fallback file created as `0600` on Unix. Never
  expose a token through config, diagnostics, or cache keys.
- Use `Api::sanitize_server_url()` / `Api::sanitize_server_url_for()` for
  server-supplied playback URLs. Do not send authorization to another origin,
  allow path traversal outside the configured base path, or forward credential
  query parameters.
- A 401 from an old generation must not log out the active session.

## GTK And Async

- GTK widgets stay on the GLib main thread. Network/process work uses Tokio;
  return results through channels and `glib::spawn_future_local`.
- Keep `RefCell` borrows short. Do not hold one across await or a callback that
  can reenter the controller.
- Repeatable signal handlers must clone owned values inside each invocation
  before moving them into a `'static` future.
- Use view-local generations/cancellation for replaceable loads. Never append
  stale data after a refresh or account change.
- `gtk::Stack::add_named` takes `Some("name")`. `ListBoxRow` uses
  `connect_activate`; `ActionRow` uses `connect_activated`.
- `children()` in `src/ui/mod.rs` snapshots a container for safe clear loops.

## Playback

- Prepare playback through `playback::prepare_item_playback()` and launch via
  `PlaybackManager::play()` / `play_playlist()` so at most one mpv session runs
  at a time and logout/account switches/window close stop active playback.
- Negotiate direct play, direct stream/remux, and transcode separately. Keep
  the selected source, play method, `PlaySessionId`, resume position, and track
  choices through reporting.
- Jellyfin stream indices are not mpv track IDs. Subtitle off must explicitly
  set `sid=no`; resolve embedded audio (`--aid`, omitted on transcode) and
  subtitle tracks through IPC `track-list` (`ff-index` -> mpv `id`) and
  external subtitle URLs against the active server only.
- Allowed mpv integration flags: `--input-ipc-server`, `--http-header-fields`,
  `--aid`, `--sid`, `--sub-file`, `--start`, `--force-media-title`, and
  `--script` (for the bundled trickplay adapter). Do not add config overrides.
- Report `/Sessions/Playing` only after mpv loads, progress about every ten
  seconds, and `/Sessions/Playing/Stopped` using `seconds * 10_000_000` ticks
  via `Api::report_*_with` on the pinned `(Session, generation)`.
- Use the persistent IPC command channel. Do not open one-shot IPC clients.
- Trickplay uses Jellyfin mosaics, Linux `memfd` (`MFD_CLOEXEC`, inherited only
  by mpv via `pre_exec`), bounded decoded windows, and the bundled Lua adapter.
  Preserve its double-buffer acknowledgement protocol.

## Verification

For Rust changes, after each coherent patch run:

```sh
cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
```

Run the offline test suite once compilation permits:

```sh
env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy cargo test --offline
```

Run opt-in GTK tests individually under `gtk4-broadwayd` (`GDK_BACKEND=broadway`).
Manual server/mpv checks remain required for login/account switching, rapid
navigation, direct/remux/transcode playback, resume, tracks, keep-open, player
failure, and trickplay when touched. Do not commit, tag, or push unless asked.
