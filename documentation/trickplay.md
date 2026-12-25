# Trickplay

Agent reference for Jellyfin seek-preview images shown by `mpv`/`uosc`.

## Contract

- Use Jellyfin server-generated trickplay mosaics (never re-decode media streams).
- Preserve `~/.config/mpv/` and `uosc`; load the bundled Lua adapter per process only.
- Keep decoded frames in anonymous Linux `memfd` memory (never write decoded frames to disk).
- Bound decoded and compressed memory; cancel/ignore stale cursor requests.
- Use the persistent playback IPC socket (never open per-update IPC clients).

## Entry Points

- `src/api/models.rs`: `BaseItemDto::trickplay` and `TrickplayInfo` DTOs.
- `src/api/mod.rs`: `FIELD_DETAIL` requests `Trickplay`; `Api::get_bytes_with(&session, generation, path)` fetches authenticated tiles on the pinned `Session`.
- `src/playback/negotiate.rs`: `select_trickplay()` chooses the width nearest 320 px for the negotiated `MediaSourceId` (fetching missing manifests in `prepare_item_playback()`).
- `src/playback/trickplay.rs`: `trickplay_geometry()`, `trickplay_window_plan()`, tile LRU cache (`bytes::Bytes`), in-process `zune-jpeg` decode directly into `MAP_SHARED`-mapped `memfd` (`spawn_blocking` workers), and Linux `memfd` double-buffer state machine (`TrickplayBuffers`, stub returning `None` on non-Linux).
- `src/playback/process.rs`: `PlaybackResources` RAII lifecycle, `0o700` `/tmp` runtime fallback dir for the Lua adapter, and `Command::pre_exec` clearing `FD_CLOEXEC` only for the `mpv` child.
- `src/playback/report.rs`: `TrickplayController` inside `report_loop()`, handling initial/cursor fetches, `jellyfin-trickplay-clear` on episode transitions, and `publish_or_queue` / `acknowledge`.
- `src/playback/ipc.rs`: typed outbound commands and inbound trickplay events.
- `src/playback/thumbfast.lua`: per-process `uosc`/`thumbfast` adapter.

## Data Flow

1. `prepare_item_playback()` requests `Trickplay` and selects the manifest for the negotiated `MediaSourceId`.
2. `prepare_runtime_artifacts()` writes `thumbfast.lua` under `$XDG_RUNTIME_DIR` (or a `0o700` `/tmp` fallback) and creates two anonymous `memfd` buffers with `MFD_CLOEXEC`, clearing `FD_CLOEXEC` only in `mpv`'s `pre_exec`.
3. `TrickplayController` plans an initial window around the start/resume position, pipelines concurrent mosaic JPEG fetches (up to 4 concurrent requests, byte-bounded compressed LRU, cursor-closest tile first) directly into parallel `zune-jpeg` `spawn_blocking` workers that decode to tightly packed BGRA (`stride = width * 4`) in the inactive `MAP_SHARED`-mapped `memfd`, then publishes via `publish_or_queue` over persistent IPC.
4. Lua answers `uosc` `thumb` requests with `overlay-add`, clears the overlay without wedging `count = 0` when out of window, and requests recentering when the cursor changes microbatch (40 ms debounce on the Rust side).
5. Rust reuses overlapping decoded frames directly between `memfd` mappings, fetching and decoding only tiles with uncovered frames. Newer cursor requests abort prior async jobs, cooperatively cancel in-flight JPEG decodes, and increment the generation.
6. When Lua replies `jellyfin-trickplay-ready @fd`, Rust unlocks the inactive `memfd` for zero-page-fault reuse (releasing unused mappings on episode transitions and drop) and publishes any queued latest window.
7. Episode transitions send `jellyfin-trickplay-clear`. Dropping `PlaybackResources` or exiting `report_loop()` drops `TrickplayBuffers`, reaps `mpv`, and removes the temporary adapter directory.

## Windowing & Memory

Authoritative constants live at the top of `src/playback/trickplay.rs`:

- `TRICKPLAY_WINDOW_BYTES`: 50 MiB target for one decoded window (at most two `MAP_SHARED` `memfd` slots plus compressed tile cache; no duplicate 50 MiB Rust heap copy).
- `TRICKPLAY_MICROBATCHES`: 10 (~5 MiB each).
- `TRICKPLAY_TILE_CACHE_SIZE`: max 16 compressed mosaics.
- `TRICKPLAY_TILE_CACHE_BYTES`: max 8 MiB compressed data.

`trickplay_window_plan()` centers the cursor's microbatch except at media boundaries. Because Jellyfin serves whole mosaic JPEGs, a one-microbatch shift may fetch one full mosaic even when only missing frames are retained.

## IPC Protocol

Rust → Lua (`MpvCommand::ScriptMessageTo`):

```text
jellyfin-trickplay-window count interval_ms width height @fd first total microbatch_frames focus_microbatch
jellyfin-trickplay-clear
```

Lua → Rust (`MpvEvent`):

```text
jellyfin-trickplay-need seconds
jellyfin-trickplay-ready @fd
```

## Invariants

- Never expose Jellyfin tokens in tile URLs or logs.
- Key manifests by the negotiated `MediaSourceId`, not the first source.
- `interval` is milliseconds; playback positions are seconds.
- Window-relative byte offset: `(absolute_frame - first) * width * height * 4` (tightly packed BGRA, `stride = width * 4`).
- Never truncate the previous `memfd` before Lua acknowledges the replacement (`jellyfin-trickplay-ready`).
- Never decode JPEGs on an async runtime worker; never publish stale generations.

## Verification

Run the offline suite (`cargo test --offline`) for geometry, windowing, tile cache, decode, `memfd`/`CLOEXEC`, and acknowledgement protocol tests. Manual checks require a real Jellyfin server and `mpv`/`uosc`: initial preview, long jumps, sustained scrubbing, resume/end boundaries, episode transitions, clean exit, and no `ipc_N` broken-pipe warnings.
