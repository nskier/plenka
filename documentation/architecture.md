# Architecture

Agent reference describing the current codebase structure and invariants.

## Runtime

- `src/main.rs` starts one libadwaita application.
- GTK/libadwaita widgets stay on the GLib main thread.
- `ui::runtime()` provides one process-wide Tokio multithread runtime with bounded desktop worker threads (`available_parallelism().clamp(2, 4)`) for HTTP, WebSocket, blocking I/O, image decoding, and `mpv` management.
- UI code sends results back from Tokio via `async_channel` and applies widget updates in `glib::spawn_future_local`.

## Ownership

- `ui::app::App` is the main-thread controller (`Rc<RefCell<App>>`), owning `Api`, `StoredConfig`, `PlaybackManager`, selected server, login/main stack, `ToolbarView`/chrome widgets, root library pages, and a tracked `Vec<NavEntry>` of pushed pages (cleaned via `nav.connect_popped`).
- `Api` is cloneable and thread-safe, wrapping `Arc<Mutex<Client>>`, a lazily initialized `Arc<tokio::sync::OnceCell<reqwest::Client>>` (tuned HTTP/2 windows, gzip/br/zstd compression, cached DNS, and OS-trust TLS, also reused by `check_public_info`), `mpsc::UnboundedSender<ApiEvent>`, and `watch::Sender<u64>`. `Client` holds the mutable `Session` and session generation, deferring `reqwest::Client::build()` (including OS CA bundle parsing) off the GLib main thread.
- `Session` is the credential boundary. Authenticated `Api` calls snapshot `(session, generation)` atomically via `snapshot_with_generation()` (or accept an explicit `&Session` + `generation`) so requests never mix fields across an account switch.
- `Api::set_session()` increments the generation and wakes the WebSocket loop immediately. HTTP 401 responses and WebSocket events carry/check their originating generation before affecting the active UI.
- Views own their widgets and local state, using `Weak` / `Rc::downgrade` in signal handlers to avoid reference cycles. Actions flow back to `App` via `Navigate`/`Play` callbacks.
- `PlaybackManager` (`src/playback/manager.rs`) enforces single-active `mpv` playback. Starting new playback stops any active player first; Sign Out, account/server switch, `AuthFailed`, and window destroy call `PlaybackManager::stop()`.

## Login, Credentials & Config

- Servers/Accounts flow: Servers page selects a saved instance (Add Server validates `/System/Info/Public` and streams async UDP LAN discovery replies via `tokio::net::UdpSocket` + `async_channel`); Accounts page lists saved accounts for that server.
- Add Account authenticates against an immutable candidate `Session` via password or Quick Connect (check enabled, display code, poll up to 5 minutes, exchange secret for token). Closing the dialog cancels in-flight work; page/session generations drop stale results.
- `App::install_authenticated_session()` stops playback, resets authenticated views, updates saved server/account metadata, persists tokens on fresh login or migration/missing fallback, saves config atomically (`StoredConfig::save()`) only when changed, and installs the session.
- Auto-login overlaps stored-token lookup, HTTP client/TLS initialization, and `views_with(candidate)` on `ui::runtime()` with GTK window construction, skipping redundant disk/keyring rewrites when credentials and config are unchanged. Temporary network errors preserve saved credentials; explicit server/account navigation supersedes pending auto-login.
- Root Back navigates to Accounts, then Servers, clearing the in-memory session without deleting stored tokens. Sign Out deletes only the current account's token.
- `StoredConfig` (`src/config.rs`) stores non-secret preferences (`cache_size_mb`, `theme`, `immersive_ui`, `use_episode_images`, `play_whole_series`, library/home ordering, `device_id`, server/account metadata). Tokens live in the OS keyring plus a server/account-bound `0600` file under `0o700` `tokens/` because Linux `linux-native` keyutils does not survive reboot. Quick Connect query secrets are stripped from displayed/logged errors.

## Networking & Sync

- Authenticated HTTP calls go through centralized `send_authed` / `send_authed_url` helpers using the `MediaBrowser` authorization header, validating required `user_id`s and percent-encoding path segments. HTTP uses `hickory-resolver` for cached async DNS with a cached OS NSS fallback for `.local` mDNS / NSS-only hostnames, and shares a process-wide `OnceLock<Arc<rustls::ClientConfig>>` (`aws-lc-rs` + `rustls-platform-verifier`) with WebSocket so HTTPS and WSS enforce the same OS trust store.
- Server-supplied playback and subtitle URLs pass through `Api::sanitize_server_url()` / `Api::sanitize_server_url_for()` (only `http`/`https`, same origin, within configured base path, fragments and credential query keys stripped).
- `src/api/websocket.rs` runs a single WebSocket sync loop watching session generation (15s connect timeout, jittered exponential backoff, immediate reconnect on session switch, `KeepAlive`/`ForceKeepAlive` handling, shared OS-trust `Connector::Rustls`). Content-change messages and reconnects after drops emit `ApiEvent::ContentChanged`.
- `spawn_event_loop()` delivers `ApiEvent`s on the main loop. Local playback/watched changes set `local_content_change_until` briefly so echo events do not clobber just-updated local state.

## UI & Caches

- `src/ui/task.rs` provides `TaskSlot`, `TaskGroup`, and `TaskGuard`, pairing `AbortHandle` cancellation on replacement/drop with local and `Api` session generation checks.
- `src/ui/async_image.rs` limits concurrent fetches with a 10-permit semaphore, requests WebP (`format=Webp&quality=85`) for item images including transparent Clear Logos, streams zero-copy `bytes::Bytes` through HTTP and background disk cache writes, and decodes WebP (`libwebp-sys` with alpha + EXIF orientation), JPEG (`zune-jpeg`), and native GTK4 PNG/TIFF strictly in-process off the GLib main thread (with optional off-thread `CanvasPalette` extraction and zero `bwrap`/`glycin` spawns).
- `src/ui/cache.rs` (`CacheScope`, `CacheStore`, `read_bytes`/`write_bytes`, `sync_library`, `search_local_items`, `schedule_cache_eviction`) backs all metadata and blob-cache tracking with a single SQLite WAL + FTS5 database under `$XDG_CACHE_HOME/plenka/metadata.sqlite3` (strictly scoped by `(server_url, user_id)`, never storing access tokens). Separate WAL reader/writer connections run off the GLib main thread via `tokio::task::spawn_blocking`, sharing canonical `BaseItemDto` records across Home, Library, Detail, Series, Season, and Search views, syncing libraries incrementally via `MinDateLastSaved`, serving instant local FTS5 search merged with debounced `/Search/Hints`, and tracking image blobs for O(evicted) LRU eviction with rare background orphan reconciliation.
- Dual UI (`documentation/media-pages.md`): Clean Canvas (`src/ui/clean/`, default) and Immersive layout (`src/ui/editorial/` + `src/ui/palette.rs`, opt-in via `StoredConfig.immersive_ui` under **Preferences → General → Appearance**). Thin facade modules in `src/ui/{home,detail,series,season}.rs` dispatch to the active mode, `library.rs`/`search.rs`/`card.rs` adapt layout/alignment, and `App::set_immersive_ui()` rebuilds chrome and open views live.
- `src/ui/style.rs` registers all CSS once via `OnceLock` (Clean Canvas base + `.editorial-page` / `.app-chrome-bars`-scoped Immersive overrides) and manages the dynamic chrome palette provider (`set_chrome_palette`).
- `src/ui/media.rs` provides `rounded_image_frame`, `WatchedIndicator` (`var(--accent-bg-color)` accent circle, hidden when unwatched), `fully_watched`, and `season_fully_watched`.
- `src/ui/scenes.rs` (`SceneStrip`) backs `DetailView`'s `Scenes` strip in both Clean Canvas and Immersive modes, preferring lazy chapter stills (`/Items/{id}/Images/Chapter/{index}?maxWidth=320`) and falling back to fetching at most 1 trickplay tile (`0.jpg`) sliced off-thread into compact `gdk::MemoryTexture` frames.
- `Folder` and `BoxSet` push browse pages (`LibraryView`); `CollectionFolder` selects a root library tab; episodes can replace the visible detail page.

## Playback

- Card/action Play callbacks route directly through `App::play_item()` (`TaskSlot` + pinned `(Session, generation)`) into `playback::prepare_item_playback_with()` and `PlaybackManager::play_prepared_with()` without pushing `DetailView`/`SeriesView`: Movie/Episode launch in 1 RTT (`POST /PlaybackInfo`), Series uses `NextUp?SeriesId=<id>&Limit=1` (falling back to a `Limit=1` first episode), and Season fetches the first unplayed (or first) episode (`Limit=1`).
- `playback::prepare_item_playback_with()` (`src/playback/negotiate.rs`) skips redundant `Trickplay` refetches when detail fields are already loaded, fetches item detail only when required fields are missing, negotiates only the starting entry upfront, resolves external subtitles, and defers episode-queue discovery and missing trickplay manifest lookups into `report_loop()` so `mpv` launches immediately.
- `PlaybackManager` (`src/playback/manager.rs`) pins `(Session, generation)` before launch, rejects stale generations, creates `PlaybackResources` RAII ownership (`src/playback/process.rs`), spawns external `mpv` with only the allowed integration flags, and polls `wait_for_socket()` adaptively (10 ms → 20 ms → 50 ms) while failing fast if `mpv` exits early.
- `src/playback/ipc.rs` owns the single persistent IPC socket for events and outbound commands (single-write JSON lines), observes only low-frequency state properties (`pause`, `path`, `playlist-pos`, `core-idle`, `speed`) instead of 60 Hz `time-pos`, tracks latest playback position in a lock-free `SharedPosition` (`Arc<AtomicU64>`) refreshed on demand (`get_property time-pos`) and anchored across active playback for accurate exit/EOF snapshots, maintains stable entry IDs across dynamic `AppendPlaylist`/`PrependPlaylist` updates, monotonic `request_id`s, and `track-list` `ff-index` → mpv `id` resolution for audio (`--aid`, omitted on transcode) and subtitles (`--sid`, `sid=no` when off).
- `src/playback/report.rs` runs `report_loop()` with a non-blocking FIFO `SessionReporter` (`Api::report_playing_with`, ~10s `report_progress_with` backed by on-demand `QueryPosition`, `report_stopped_with` with bounded timeouts on the pinned session), resolves sibling episodes (`Api::episodes_for_playback_with` with slim `FIELD_PLAYBACK`) plus sliding-window negotiation (`current + 1` then `current - 1`, advancing on `MpvEvent::Loaded`) in the background via `Api::playback_info_with` while appending/prepending `.m3u8` files over persistent IPC, and runs lazy zero-startup trickplay.
- Playback completion emits `ContentChanged` only when its originating generation is still active.
- Trickplay seek previews are documented in `documentation/trickplay.md`.

## Testing

- Offline unit/contract tests live next to code across `api`, `config`, `playback`, `ipc`, `trickplay`, `ui::async_image`, `ui::cache`, `ui::search`, `ui::task`, `ui::card`, `ui::media`, `ui::palette`, and `ui::scenes`.
- Opt-in Broadway GTK tests (run individually under `gtk4-broadwayd` with `GDK_BACKEND=broadway`) cover CSS parsing, live Immersive layout toggling, cross-view SQLite caching/skip-rerender/instant FTS5 search, direct-to-`mpv` card playback, warm-cache `DetailView::load_and_play`, server/account navigation, auto-login zero-rewrite behavior, password/Quick Connect auth, card widths and flush progress bars, watched-indicator contrast/accent tracking, and layout contracts for both Clean Canvas and Immersive views.
- Real desktop keyring persistence across reboot, real-server discovery/Quick Connect, and live `mpv`/`uosc`/trickplay playback still require manual verification.
