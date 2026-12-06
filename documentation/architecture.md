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
- `App` owns the current `Api`, config, selected server, login/main stack, root library pages, and the currently retained detail/series/season page.
- `Api` is cloneable and thread-safe. It owns `Arc<Mutex<Client>>`; `Client` owns the mutable `Session`, `reqwest::Client`, and session generation.
- `Session` is the credential boundary. Use a cloned snapshot for work that must remain bound to one server/account.
- `Api::set_session()` increments the generation. API auth failures and WebSocket events check it before affecting the active UI.
- Views own widgets and local render state, but navigation/play actions route through `Navigate`/`Play` callbacks to `App`.
- Playback is currently task-local: `play()` spawns a report loop that owns one mpv child. There is no application-level playback manager.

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

- Jellyfin requests use the `MediaBrowser` authorization header built by `Session`.
- Server-supplied playback URLs go through `Api::sanitize_server_url()` before use; foreign origins and credential query keys are rejected/removed.
- One WebSocket loop reconnects while authenticated. Content-changing messages emit `ApiEvent::ContentChanged`; reconnect also emits a refresh event.
- Auth-failure events carry their originating generation, checked again when consumed on the GTK thread so queued failures cannot sign out a newly selected account.
- There is no active polling synchronizer. `Api::content_fingerprint()` is unused legacy code; do not use it for refreshes.
- `ApiEvent`s return to the main loop in `register_views()`. Local playback changes suppress detail-page refreshes briefly to avoid replacing a just-updated local state.

## UI And Caches

- Home loads Continue Watching, Next Up, and per-library Latest shelves. Its generation drops stale refresh results.
- Search uses a 75 ms cancellable typing debounce, lightweight item fields, one API session snapshot, and stale query/account rejection. Cards render lazily in eight-row batches.
- Library pages fetch up to 200 items, then append cards on scroll in batches of eight rows. Existing cards may remain visible while a refresh runs.
- Series, detail, and images have disk caches under `$XDG_CACHE_HOME/jellyfin-mpv`; cache keys include server URL and user ID. The configured cache limit evicts oldest files across the cache tree.
- Image and home/series loads use local generations. Do not assume every view or controller callback has complete cancellation/stale-result protection.
- Series, season, and detail pages currently have no backdrop. The former backdrop renderer, artwork loading, fades, and allocation observers have been removed. Foreground titles, controls, and artwork use ordinary GTK layouts as a baseline for rebuilding. `ui/media.rs` retains the shared fixed-size rounded image frame for episode thumbnails and card artwork.
- Detail artwork uses separate wide/compact layouts sharing one loaded texture. Movies use their portrait primary-image ratio, defaulting to 2:3, while episode thumbnails use 16:9. Breakpoints select the layout without changing the item's artwork shape.
- The shared watched indicator is a filled desktop-accent circle, hidden entirely for unwatched items. Image cards use a 16px circle with a dark rim and soft shadow; season buttons use a smaller, flat 10px circle. Season completion uses all available episode states, with the server summary as fallback when the episode list is incomplete; progress alone does not imply completion. Series refreshes and local watched toggles update the displayed indicators.
- `Folder` and `BoxSet` open browse pages. `CollectionFolder` selects a root library. Other items open detail; episodes can replace the current visible detail page.

## Playback

- `playback::negotiate()` chooses a source/mode and returns the URL, media source, play method, session ID, and resume position.
- `playback::play()` starts one item; `playback::play_playlist()` starts an ordered season queue at a selected episode. Both use external `mpv`, a unique IPC socket, and only the allowed integration flags without overriding user configuration.
- The General preferences switch controls whether episode playback queues the current season or every episode in the series. It defaults to the current season and is persisted in `StoredConfig`.
- `ipc::reader()` is the single persistent connection for observations and outbound commands.
- After each mpv playlist entry loads, playback reports that episode as started, reports progress about every ten seconds, and reports it stopped at file boundaries with actual position ticks.
- Track stream indices are Jellyfin indices, not mpv IDs; `ipc` resolves embedded subtitle selection after player track data arrives.
- Playback completion refreshes content only if its originating API generation is still current.
- Trickplay is documented separately in `documentation/trickplay.md`.

## Testing

- Contract/unit tests live next to code, primarily API, config, playback, and IPC modules.
- `tests/NEXT_STAGE.md` is a gap/acceptance list, not evidence that those scenarios pass.
- An opt-in GTK/mock-server test covers server/account Back navigation, saved-account switching, server discovery startup, password login, Quick Connect approval/cancellation, and credential isolation. Run it with a GTK display using `cargo test --offline server_account_navigation_password_and_quick_connect -- --ignored --nocapture`. A headless display can be provided by `gtk4-broadwayd` with `GDK_BACKEND=broadway` and `BROADWAY_DISPLAY` set to its display number.
- Opt-in GTK tests cover media-card dimensions, episode thumbnail allocations, series foreground layout, movie/episode artwork shapes, rounded clipping, watched-indicator contrast, accent changes, and absence on unwatched items. Backdrop rendering assertions have been removed. Run each GTK test in a separate process because GTK initialization is thread-bound.
- Other GTK interactions, real keyring durability, real-server discovery/Quick Connect, and mpv child lifecycle still require manual end-to-end checks.
