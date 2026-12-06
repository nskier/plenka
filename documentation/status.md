# Current Status

Implemented:

- GTK4/libadwaita browse UI: login, discovery, search, home shelves, root libraries, folders/collections, series/seasons, details, preferences, and lazy poster cards.
- Multiple saved server instances and accounts per server, with Servers/Accounts selection pages, add dialogs, automatic discovery on Add Server, and Quick Connect code approval on Add Account. Root Back navigation preserves saved credentials.
- Session generation guards for API auth failures and WebSocket events.
- Token persistence through Linux native keyring and separate server/account-bound `0600` fallback files, with migration of the legacy single account and token.
- WebSocket-driven content refresh; no periodic polling.
- Series/season/detail pages use foreground GTK layouts after removal of the old backdrop implementation. Movie artwork stays portrait-shaped across wide/compact layouts; episode thumbnails remain rounded 16:9 images. Fully watched items have desktop-accent circles. Image-card circles have a thin dark rim and soft shadow; season buttons use smaller flat circles.
- Playback negotiation, external mpv launch, season playlists, persistent IPC, per-entry reporting, embedded/external subtitle handling, and Linux trickplay previews.
- Focused API/config/playback/IPC/trickplay tests, plus an opt-in GTK/mock-server test for connection-page navigation, account switching, password login, and Quick Connect approval/cancellation.

Not complete or not proven:

- Backdrop rebuilding has not started. The current pages are a no-backdrop baseline.
- No single playback manager. A second play request can overlap an existing player; logout does not explicitly stop an active player.
- Several browse UI callbacks use `try_borrow_mut()` and may drop work during reentrancy. Not every page request is session-tagged or cancellable.
- Automatic cache cleanup is size-based only; old account/server files may remain until evicted.
- Token fallback behavior is tested, but persistence through a real desktop keyring across restart has not been verified.
- GTK coverage includes the connection-page flow and focused media rendering/layout tests. There are no fake-mpv process tests. Real-server discovery, password/Quick Connect login, rapid account/server switching, restart durability, and watched-state synchronization still need manual verification.
- Trickplay `memfd` transport is Linux-only.

Before declaring a related area complete, run the relevant automated checks and manually test the matching scenario in `tests/NEXT_STAGE.md`.
