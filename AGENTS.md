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

Browse/login/search, scoped caches, WebSocket-driven refresh, external-mpv playback,
persistent IPC, reporting, tracks, and Linux trickplay are implemented. The
remaining ownership, stale-view, and end-to-end testing gaps are listed below;
do not describe them as complete.

## Current Boundaries

- `src/ui/app.rs`: main-thread controller, login/main transition, navigation,
  preferences, authenticated-view reset, WebSocket event handling.
- `src/ui/*`: GTK views. `Navigate`/`Play` callbacks return actions to `App`.
- `src/ui/mod.rs`: process-wide Tokio runtime bridge and GTK helpers.
- `src/api/mod.rs`: Jellyfin HTTP, WebSocket, `Session`, generation guard, and
  URL sanitization. `src/api/models.rs` contains explicit Serde DTOs.
- `src/config.rs`: non-secret preferences/device identity and keyring/fallback
  token persistence.
- `src/playback/mod.rs`: negotiation, external mpv launch, reporting,
  trickplay. `src/playback/ipc.rs` owns the persistent mpv IPC connection.

`App` owns the current `Api` and configuration on the GTK thread.
`Api::set_session()` increments its generation. Use immutable `Session`
snapshots for session-bound work and prevent old work from changing a new
session. This protection is incomplete in some views; do not weaken it.

## Known Gaps

- Playback has no application-level manager: replacement playback and logout
  cleanup are not implemented. Do not claim otherwise.
- Some UI callbacks use `try_borrow_mut()` and can drop work; do not add more
  silent drops where correct ownership is possible.
- Not every view request is cancellable/session-tagged.
- GTK interactions, real keyring durability, and mpv process ownership lack
  automated end-to-end tests.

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
- Use `Api::sanitize_server_url()` for server-supplied playback URLs. Do not
  send authorization to another origin or forward credential query parameters.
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

- Negotiate direct play, direct stream/remux, and transcode separately. Keep
  the selected source, play method, `PlaySessionId`, resume position, and track
  choices through reporting.
- Jellyfin stream indices are not mpv track IDs. Subtitle off must explicitly
  set `sid=no`; resolve embedded tracks through IPC and external subtitle URLs
  against the active server only.
- Allowed mpv integration flags: `--input-ipc-server`, `--http-header-fields`,
  `--aid`, `--sid`, `--sub-file`, and `--start`. Do not add config overrides.
- Report `/Sessions/Playing` only after mpv loads, progress about every ten
  seconds, and `/Sessions/Playing/Stopped` using `seconds * 10_000_000` ticks.
- Use the persistent IPC command channel. Do not open one-shot IPC clients.
- Trickplay uses Jellyfin mosaics, Linux `memfd`, bounded decoded windows, and
  the bundled Lua adapter. Preserve its double-buffer acknowledgement protocol.

## Verification

For Rust changes, after each coherent patch run:

```sh
cargo check --message-format short
cargo fmt --check
```

Run relevant tests once compilation permits. Existing contract tests can run
offline with:

```sh
cargo test --offline contract_tests -- --nocapture
```

Manual server/mpv checks remain required for login/account switching, rapid
navigation, direct/remux/transcode playback, resume, tracks, keep-open, player
failure, and trickplay when touched. Do not commit, tag, or push unless asked.
