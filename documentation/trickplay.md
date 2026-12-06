# Trickplay

Agent reference for Jellyfin seek-preview images shown by mpv/uosc.

## Contract

- Use Jellyfin server-generated trickplay mosaics, not stream re-decoding.
- Preserve the user's mpv configuration and uosc installation.
- Never write decoded frames to the filesystem.
- Keep decoded data bounded and replace stale cursor requests.
- Use the playback IPC connection; do not open per-update IPC clients.

## Entry Points

- `src/api/models.rs`: `BaseItemDto::trickplay` and `TrickplayInfo` DTOs.
- `src/api/mod.rs`: `FIELD_DETAIL` requests `Trickplay`; `Api::get_bytes_with(&session, generation, path)` fetches authenticated tiles against the pinned `Session`.
- `src/playback/negotiate.rs`: `select_trickplay()` selects the width nearest 320 px for the negotiated `MediaSourceId` (fetching missing `Trickplay` manifests inside `prepare_item_playback()`).
- `src/playback/trickplay.rs`: geometry validation, window planning, tile LRU cache, JPEG->BGRA decode (`spawn_blocking`), and Linux `memfd` double-buffer state machine (`TrickplayBuffers`, with a non-Linux stub returning `None`).
- `src/playback/process.rs`: `PlaybackResources` RAII lifecycle, `0o700` `/tmp` runtime fallback dir, and `Command::pre_exec` clearing `FD_CLOEXEC` only for the `mpv` child.
- `src/playback/report.rs`: `TrickplayController` inside `report_loop()`, driving initial/cursor fetches, `jellyfin-trickplay-clear` on episode transitions, and `publish_or_queue` / `acknowledge`.
- `src/playback/ipc.rs`: typed outbound commands and inbound trickplay events.
- `src/playback/thumbfast.lua`: per-process uosc/thumbfast adapter.

## Data Flow

1. Detail loading and `prepare_item_playback()` request the Jellyfin `Trickplay` field.
2. Playback selects the manifest belonging to the negotiated `MediaSourceId`.
3. `prepare_runtime_artifacts()` writes the small bundled Lua adapter under `$XDG_RUNTIME_DIR` (or a `0o700` `/tmp` fallback) and loads it only for that mpv process.
4. Two anonymous Linux `memfd` buffers are created with `MFD_CLOEXEC` before mpv starts; `Command::pre_exec` clears `FD_CLOEXEC` only for the mpv child so unrelated subprocesses never inherit them.
5. The initial window is planned around the resume/start position.
6. Required JPEG mosaics are fetched with `Api::get_bytes_with`, decoded to BGRA in `spawn_blocking`, written to the inactive `memfd` in `spawn_blocking`, and published through `publish_or_queue` over the persistent IPC command channel.
7. Lua receives uosc `thumb` requests, renders the indexed frame with `overlay-add`, clears the overlay without wedging `count = 0` when out of window, and requests recentering when the cursor changes microbatch.
8. Rust reuses overlapping decoded frames and fetches only server tiles needed by the exposed edge.
9. Lua acknowledges the new descriptor (`jellyfin-trickplay-ready`); Rust truncates the old `memfd` in `spawn_blocking` and publishes any queued latest window.
10. Episode transitions emit `jellyfin-trickplay-clear` so stale overlays are cleared when switching episodes.

## Windowing

Authoritative constants are near the top of `src/playback/trickplay.rs`:

- `TRICKPLAY_WINDOW_BYTES`: 50 MiB decoded window target.
- `TRICKPLAY_MICROBATCHES`: 10; each microbatch targets about 5 MiB.
- `TRICKPLAY_TILE_CACHE_SIZE`: at most 4 compressed mosaics.
- `TRICKPLAY_TILE_CACHE_BYTES`: at most 8 MiB compressed data.

`trickplay_geometry()` validates the manifest and derives frame/tile sizes.
`trickplay_window_plan()` is pure window geometry. It keeps the cursor's microbatch near the center except at media boundaries.

Jellyfin transfers complete mosaic JPEGs. A one-microbatch shift can therefore require one complete compressed mosaic even though only missing decoded frames are retained.

## Scheduling

- Two tile HTTP requests may run concurrently.
- Compressed tiles use a playback-local byte-bounded LRU.
- JPEG decoding and BGRA conversion run in Tokio's blocking pool.
- Cursor-triggered work has a 40 ms debounce.
- A newer request aborts the prior async job and increments a generation.
- Results with an old generation are ignored.
- A blocking decode already running cannot be forcibly stopped, but its result cannot be published after replacement.

## Memory And Files

- Decoded images are held in anonymous `memfd` memory, not normal files.
- The Lua adapter itself is a small temporary file; it is not image data.
- Double buffering is required for safe, flicker-free publication. `TrickplayBuffers::publish_or_queue` queues the latest window while waiting for `jellyfin-trickplay-ready`, and the old buffer is truncated in `spawn_blocking` only after Lua acknowledges the active descriptor.
- `TRICKPLAY_WINDOW_BYTES` bounds one decoded Rust window, not total process RSS. During a replacement, old/new decoded data, memfd copies, decoded JPEG mosaics, and the compressed cache can coexist briefly.
- `PlaybackResources` RAII drop and `report_loop` completion drop `TrickplayBuffers`, terminate/reap `mpv`, and remove the adapter directory on normal exit, replacement, cancellation, and startup error paths.

## IPC Protocol

Rust to Lua, via `MpvCommand::ScriptMessageTo`:

```text
jellyfin-trickplay-window count interval_ms width height @fd first total microbatch_frames focus_microbatch
```

Lua to Rust, received as `MpvEvent`:

```text
jellyfin-trickplay-need seconds
jellyfin-trickplay-ready @fd
```

All messages use the persistent playback IPC socket. Reintroducing one-shot IPC connections causes mpv `Broken pipe`/`Connection reset by peer` diagnostics when later broadcasts target closed clients.

## Invariants

- Never expose Jellyfin tokens in tile URLs or logs.
- Key manifests by the negotiated media source, not the first source.
- `interval` is milliseconds; playback positions are seconds.
- Frame offsets are relative to the current window: `(absolute_frame - first) * width * height * 4`.
- BGRA rows are tightly packed with stride `width * 4`.
- Do not truncate the previous memfd before Lua acknowledges the replacement.
- Do not perform JPEG decoding on an async runtime worker.
- Do not publish stale generations.

## Known Constraints

- The transport is Linux-specific because it uses `memfd_create` and inherited file descriptors (non-Linux compiles with a stub `TrickplayBuffers` returning `None`).
- A cancelled `spawn_blocking` decode may finish in the background, although its stale result is ignored.

## Verification

Run:

```sh
cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy cargo test --offline
```

Manual checks require a real Jellyfin server and mpv/uosc: initial preview, long jumps, sustained left/right scrubbing, resume start, end boundaries, process exit, and absence of `ipc_N` broken-pipe warnings.
