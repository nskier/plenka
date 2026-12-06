# Architecture

Agent reference. This describes current code, not the intended end state.

## Runtime

- `main.rs` starts one libadwaita application.
- GTK/libadwaita work stays on the GLib main thread.
- `ui::runtime()` is one process-wide Tokio multithread runtime for HTTP, WebSocket, mpv, and blocking work.
- UI code sends work to Tokio through `async_channel`; GTK updates happen in `glib::spawn_future_local`.
- Do not move GTK widgets into Tokio tasks.

## Ownership

- `ui::app::App` is the controller, held as `Rc<RefCell<App>>` on the main thread.
- `App` owns the current `Api`, `StoredConfig`, `PlaybackManager`, selected server, login/main stack, root library pages, and a tracked `Vec<NavEntry>` of pushed detail/series/season/folder pages (cleaned via `nav.connect_popped`).
- `Api` is cloneable and thread-safe. It owns private `Arc<Mutex<Client>>` and `mpsc::UnboundedSender<ApiEvent>` + `watch::Sender<u64>` state; `Client` owns the mutable `Session`, shared `reqwest::Client`, and session generation.
- `Session` is the credential boundary. Every `Api` endpoint acquires one atomic `(session, generation) = self.snapshot_with_generation()` (or accepts an explicit `&Session` + `generation`) so no request mixes fields across a session switch.
- `Api::set_session()` increments the generation and notifies the WebSocket task immediately. API 401 responses and WebSocket events check the originating generation before affecting the active UI.
- Views own widgets and local render state, using `Weak` / `Rc::downgrade` in signal handlers to avoid reference cycles; navigation/play actions route through `Navigate`/`Play` callbacks to `App`.
- `PlaybackManager` (`src/playback/manager.rs`) is an application-level single-session coordinator owned by `App`. Starting a new playback stops any active player first; Sign Out, account/server switching, `AuthFailed`, and window destroy call `PlaybackManager::stop()`.

## Login And Logout

1. The Servers page selects a saved instance. Its add dialog validates public server info and automatically discovers local servers. The Accounts page lists that server's saved accounts.
2. The add-account dialog authenticates against an immutable candidate `Session`, then returns the result to `App`. Quick Connect checks availability, displays the issued code, polls approval for up to five minutes, then exchanges the secret for an access token. Closing the dialog cancels authentication/polling; page/session generations reject stale results.
3. `App::install_authenticated_session()` resets authenticated views, remembers the server/account, persists its token, then installs the session. Other accounts' credentials are retained.
4. Auto-login restores the last authenticated account and validates its token with `views_with(candidate)`. Explicit server/account navigation or opening an add dialog supersedes pending auto-login. Connection failures preserve saved credentials.
5. Back from a root browse page opens Accounts; Back from Accounts opens Servers. Both clear the in-memory session and authenticated views without deleting saved tokens. Sign Out deletes only the current account's token and leaves its row available for reauthentication.

Add Server and Add Account dialogs use a 480px preferred content width and follow
their natural content height as discovery results or Quick Connect instructions
appear. The scroller caps natural height for long content.

Do not write access tokens to URLs, normal config, caches, logs, or diagnostics. `StoredConfig` keeps preferences, server metadata, account IDs/usernames, and the last authenticated identity. Each token is stored in the OS keyring and a server/account-bound `0600` file under `tokens/` so keyring availability does not block startup. Legacy single-account config/token files migrate when loaded/saved. The one-time Quick Connect secret uses the protocol-required query on `/QuickConnect/Connect`; errors from that request strip URLs so the secret is not displayed or logged.

The `linux-native` keyring backend uses the kernel's in-memory keyutils store,
not the desktop Secret Service. It loses credentials on reboot. Keep the fallback
file even after a successful keyring write. Failed auto-login requests preserve
saved credentials so a temporary connection failure does not erase the account.

## Networking And Updates

- Jellyfin requests use the `MediaBrowser` authorization header built by `Session` via centralized `send_authed` / `send_authed_url` helpers, validating required `user_id`s and percent-encoding path segments.
- Server-supplied playback and subtitle URLs go through `Api::sanitize_server_url()` / `Api::sanitize_server_url_for()` before use; only `http`/`https` are permitted, fragments and credential query keys are stripped, and foreign origins or `..` path traversals escaping the configured base path are rejected.
- `src/api/websocket.rs` runs one WebSocket sync loop driven by `tokio::sync::watch` on session generation (15s connect timeout, jittered exponential backoff, immediate reconnect on session switch, `KeepAlive`/`ForceKeepAlive` handling). Content-changing messages emit `ApiEvent::ContentChanged`; reconnecting after a dropped connection emits a refresh.
- Auth-failure events carry their originating generation across all authenticated endpoints, checked again when consumed on the GTK thread so queued failures cannot sign out a newly selected account.
- There is no active polling synchronizer; all obsolete polling/fingerprinting helpers have been removed.
- `ApiEvent`s return to the main loop in `spawn_event_loop()`. Local playback/watched changes suppress detail-page refreshes briefly (`local_content_change_until`) to avoid replacing a just-updated local state.

## UI And Caches

- `src/ui/task.rs` provides `TaskSlot`, `TaskGroup`, and `TaskGuard`, combining `AbortHandle` cancellation on replacement/drop with local and `Api` session generation checks across browse views (`home`, `library`, `search`, `series`).
- Home loads Continue Watching, Next Up, and per-library Latest shelves; `library` and `search` share `LazyCardGrid` for lazy eight-row rendering; `async_image` limits concurrent image fetches with a 10-permit semaphore.
- `src/ui/cache.rs` (`CacheScope`, `read_bytes`/`write_bytes`, `read_json`/`write_json`/`list_json`, `schedule_cache_eviction`) isolates disk caches under `$XDG_CACHE_HOME/jellyfin-mpv/<namespace>/<account_hash>/` and validates `(server_url, user_id)` inside JSON payloads. All filesystem reads, atomic writes, and debounced cache eviction run on `tokio::task::spawn_blocking`.
- `src/ui/style.rs` (`style::ensure_registered()`) registers all application CSS once via `OnceLock` and uses `var(--accent-bg-color)` for accent-tracking indicators.
- Series, season, and detail pages currently have no backdrop. The former backdrop renderer, artwork loading, fades, and allocation observers have been removed. Foreground titles, controls, and artwork use ordinary GTK layouts as a baseline for rebuilding. `ui/media.rs` retains the shared fixed-size rounded image frame for episode thumbnails and card artwork.
- Detail artwork uses separate wide/compact layouts sharing one loaded texture. Movies use their portrait primary-image ratio, defaulting to 2:3, while episode thumbnails use 16:9. Breakpoints select the layout without changing the item's artwork shape.
- The shared watched indicator is a filled desktop-accent circle (`var(--accent-bg-color)`), hidden entirely for unwatched items. Image cards use a 14px circle with a dark rim and soft shadow; season buttons use a smaller, flat 10px circle. Season completion uses `media::season_fully_watched` with all available episode states and server summary fallback. Series refreshes and local watched toggles update the displayed indicators.
- `Folder` and `BoxSet` open browse pages (`LibraryView` with both navigate and play callbacks wired). `CollectionFolder` selects a root library. Other items open detail; episodes can replace the current visible detail page.

## Playback

- `playback::prepare_item_playback()` (`src/playback/negotiate.rs`) fetches item/trickplay metadata if missing, orders season or whole-series episode queues, negotiates only the starting entry upfront (`negotiate()`), resolves external subtitles, and selects the trickplay manifest.
- `PlaybackManager::play_prepared()`, `play()`, and `play_playlist()` (`src/playback/manager.rs`) pin `(Session, generation)` once before launch, prepare `PlaybackResources` RAII ownership (`src/playback/process.rs`), spawn external `mpv` with only the allowed integration flags (`--force-media-title`, `--input-ipc-server`, `--http-header-fields`, `--sid`, `--sub-file`, `--start`, `--script`), and fast-fail `wait_for_socket()` if `mpv` exits early.
- The General preferences switch controls whether episode playback queues the current season or every episode in the series. It defaults to the current season and is persisted in `StoredConfig`.
- `ipc::playlist_reader_with_ids()` (`src/playback/ipc.rs`) owns the single persistent IPC connection for observations and outbound commands, using stable entry IDs across dynamic `AppendPlaylist`/`PrependPlaylist` updates, monotonic `request_id`s, and `track-list` `ff-index` -> mpv `id` resolution for both `--aid` (omitted on transcode) and `--sid`.
- `report::report_loop()` (`src/playback/report.rs`) drives a non-blocking FIFO `SessionReporter` calling `Api::report_playing_with`, `Api::report_progress_with` (~10s), and `Api::report_stopped_with` with bounded timeouts against the pinned `(Session, generation)`, and lazily negotiates deferred `after` (nearest-next first) and `before` episodes in the background via `Api::playback_info_with` while attaching dynamic `.m3u8` batches over persistent IPC.
- Playback completion emits `ContentChanged` only if its originating API generation is still current.
- Trickplay is documented separately in `documentation/trickplay.md`.

## Testing

- Automated unit/contract tests live next to code across `api`, `config`, `playback`, `ipc`, `trickplay`, `ui::async_image`, `ui::cache`, `ui::task`, `ui::card`, and `ui::media` (111 offline tests).
- Six opt-in GTK tests (run individually in separate processes under `gtk4-broadwayd` with `GDK_BACKEND=broadway` and `BROADWAY_DISPLAY`) cover server/account navigation, password/Quick Connect login, credential isolation, media-card widths, detail movie/episode artwork aspect ratios, rounded clipping + watched-indicator contrast/accent tracking, season thumbnail allocations, and series viewport layout.
- Other GTK interactions, real desktop keyring durability across restart, real-server discovery/Quick Connect, and live `mpv`/`uosc` process end-to-end playback still require manual verification.
