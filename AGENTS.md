# AGENTS.md

## Product

`jellyfin-mpv` is a Rust 2021 GTK4/libadwaita Jellyfin video client that launches the user's local `mpv` as a separate process. Preserve `~/.config/mpv/` and `uosc`; pass only the allowed integration flags (`--input-ipc-server`, `--http-header-fields`, `--aid`, `--sid`, `--sub-file`, `--start`, `--force-media-title`, `--script`) and never embed a player or override mpv config, filters, cache, terminal, screenshots, or shaders.

## References

- `documentation/architecture.md` — read before cross-module work, session/ownership changes, or modifying API/cache/playback boundaries.
- `documentation/media-pages.md` — read before editing Clean Canvas or Immersive layout views, backdrops, adaptive palettes, or UI CSS.
- `documentation/trickplay.md` — read before changing seek previews, `memfd` buffers, or `src/playback/thumbfast.lua`.
- `documentation/status.md` — read before claiming an area is complete or automated.

## Protocol & Security

- Authenticate via `Authorization: MediaBrowser Client="jellyfin-mpv", Device=..., DeviceId=..., Version=..., Token=...`. Keep access tokens out of URLs, logs, diagnostics, normal config, and cache keys.
- Jellyfin DTOs default to `#[serde(rename_all = "PascalCase")]`; map exceptions (`Type`, `ServerName`) explicitly.
- Store credentials separately from preferences: write both OS keyring and a server/account-bound `0600` fallback file under `0o700` `tokens/`. Keep the fallback after keyring writes (`linux-native` keyutils does not survive reboot).
- Sanitize all server-supplied playback and subtitle URLs with `Api::sanitize_server_url()` / `Api::sanitize_server_url_for()` (same origin, within base path, no credential query parameters).
- Acquire `(session, generation)` atomically via `Api::snapshot_with_generation()`. Check the originating generation on every async result, WebSocket event, and HTTP 401 so stale sessions cannot mutate or sign out the active account.

## GTK & UI

- Keep GTK widgets on the GLib main thread. Run network, disk, decode, and process work on `ui::runtime()` (Tokio) and relay results via `async_channel` + `glib::spawn_future_local`.
- Keep `RefCell` borrows short: release them before `.await` or any GTK call/signal that can reenter `App` (defer chrome/palette sync with `glib::idle_add_local_once`).
- Clone owned values inside repeatable signal handlers before moving into `'static` futures, use `Weak`/`Rc::downgrade` to prevent cycles, cancel replaceable loads with `TaskSlot`/`TaskGroup`/`TaskGuard`, and snapshot containers with `ui::children()` before clearing.
- GTK4 gotchas: `gtk::Stack::add_named` takes `Some("name")`; `ListBoxRow` uses `connect_activate` while `ActionRow` uses `connect_activated`; `gdk::Texture::download` returns native-endian premultiplied `CAIRO_FORMAT_ARGB32` (not RGBA).
- Dual UI: Clean Canvas (`src/ui/clean/`) is the default; Immersive layout (`src/ui/editorial/`) is opt-in via `StoredConfig.immersive_ui` and switches live. Scope Immersive CSS overrides under `.editorial-page` / `.app-chrome-bars`. Avoid `gtk::DropDown` and `gtk::ListBoxRow` (`row` CSS nodes) on adaptive-polarity pages because user GTK themes override `row label` color at `PRIORITY_USER`.

## Playback

- Prepare playback via `playback::prepare_item_playback()` and launch via `PlaybackManager::play()` / `play_playlist()` so at most one `mpv` session runs and Sign Out, account/server switch, `AuthFailed`, and window destroy stop playback cleanly.
- Negotiate direct play, direct stream/remux, and transcode separately; carry source, play method, `PlaySessionId`, resume position, and track choices through reporting.
- Jellyfin stream indices are not mpv track IDs: set `sid=no` explicitly for subtitles off, resolve embedded audio (`--aid`, omitted on transcode) and subtitles via IPC `track-list` (`ff-index` -> mpv `id`), and sanitize external subtitle URLs against the active server.
- Use the single persistent IPC connection (`src/playback/ipc.rs`); never open one-shot IPC clients.
- Report `/Sessions/Playing` after mpv loads, progress every ~10s, and `/Sessions/Playing/Stopped` in `seconds * 10_000_000` ticks via `Api::report_*_with` on the pinned `(Session, generation)`.
- Preserve Linux `memfd` trickplay (`MFD_CLOEXEC`, inherited only by `mpv` via `pre_exec`) and its double-buffer acknowledgement protocol.

## Verification

After each coherent Rust change, run:

```sh
cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy cargo test --offline
```

Run opt-in GTK tests individually in separate processes under `gtk4-broadwayd` (`GDK_BACKEND=broadway BROADWAY_DISPLAY=:N`). Real-server/mpv/uosc end-to-end flows and desktop keyring reboot durability still require manual checks when touched. Do not commit, tag, or push unless asked.
