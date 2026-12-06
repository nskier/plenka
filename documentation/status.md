# Current Status

Implemented:

- GTK4/libadwaita browse UI: login, discovery, search, home shelves, root libraries, folders/collections, series/seasons, details, preferences, and lazy poster cards.
- Multiple saved server instances and accounts per server, with Servers/Accounts selection pages, add dialogs, automatic discovery on Add Server, and Quick Connect code approval on Add Account. Root Back navigation preserves saved credentials.
- Atomic config writes (`StoredConfig::save`), persisted generated `device_id`, `0o700` token directory, and token persistence through Linux native keyring plus server/account-bound `0600` fallback files with legacy single-account migration.
- Session generation guards across all authenticated HTTP endpoints (`Api::snapshot_with_generation` + `AuthFailed` on 401), generation-watched WebSocket sync (`src/api/websocket.rs`), and cancellable session-tagged view loads (`ui::task::{TaskSlot, TaskGroup, TaskGuard}`).
- Account-scoped non-blocking disk caches (`ui::cache::CacheScope` + `tokio::task::spawn_blocking` + debounced eviction) for images, libraries, series, and item details; `refresh_cached_*` reads only the active `(server_url, user_id)` directory.
- Consolidated CSS registration (`ui::style::ensure_registered`) using `var(--accent-bg-color)`, cycle-free GTK signal/widget ownership (`Weak` / `Rc::downgrade`), and tracked navigation entry cleanup (`nav.connect_popped`).
- Series/season/detail pages use foreground GTK layouts after removal of the old backdrop implementation. Movie artwork stays portrait-shaped across wide/compact layouts; episode thumbnails remain rounded 16:9 images. Fully watched items have accent circles (`var(--accent-bg-color)`). Image-card circles have a thin dark rim and soft shadow; season buttons use smaller flat circles.
- Application-level `PlaybackManager` enforcing single-active `mpv` playback, clean replacement on new play, and deterministic shutdown (`quit` + bounded `/Sessions/Playing/Stopped` + child reap + RAII `PlaybackResources` cleanup) on Sign Out, account/server switch, `AuthFailed`, and window destroy.
- Playback preparation (`prepare_item_playback`), negotiation, season/series playlists, persistent IPC (monotonic `request_id`, `ff-index` audio/subtitle track resolution), session-pinned `Api` reporting (`SessionReporter`), and Linux trickplay previews (`MFD_CLOEXEC` + `pre_exec`, `spawn_blocking` decode/`memfd` writes, double-buffer ack gating).
- Automated unit/contract tests across API, config, playback, IPC, trickplay, cache, and task modules, plus 6 opt-in Broadway GTK tests (connection navigation/auth, card width, detail artwork aspect, watched marker rendering, season thumbnail allocation, series viewport layout).

Not complete or not proven:

- Backdrop rebuilding has not started. The current pages are a no-backdrop baseline.
- Automatic cache cleanup is size-based only; files from removed/unused accounts remain on disk until size-evicted (though `CacheScope` prevents cross-account reads).
- Token fallback behavior is tested, but persistence through a real desktop keyring across restart has not been verified.
- Automated playback tests use fake sockets and dummy sleep processes rather than a real `mpv`/`uosc` binary. Real-server discovery, password/Quick Connect login, rapid account/server switching, restart durability, watched-state synchronization, and live `mpv`/trickplay playback still need manual verification.
- Trickplay `memfd` transport is Linux-only (non-Linux compiles with a stub `TrickplayBuffers`).
