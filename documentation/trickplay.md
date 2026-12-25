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
- `src/playback/negotiate.rs`: `select_trickplay()` chooses the width nearest 320 px for the negotiated `MediaSourceId`. When an item was launched via fast-start without `Trickplay` in its DTO, `PlayOptions::trickplay_pending` defers the lightweight `Fields=Trickplay` lookup into `report_loop()` so launch never blocks on it.
- `src/playback/trickplay.rs`: `trickplay_geometry()`, `window_plan()`, `send_trickplay_info()`, `fetch_cached_tile_bytes()`, tile LRU cache (`TrickplayTileCache` keyed by `(item_id, media_source_id, width, tile_index)` storing `bytes::Bytes` and backed by account-scoped `CacheScope` disk cache for compressed JPEGs only), in-process `zune-jpeg` decode directly into `MAP_SHARED`-mapped `memfd` (`spawn_blocking` workers), and Linux `memfd` double-buffer state machine (`TrickplayBuffers`, stub returning `None` on non-Linux).
- `src/playback/process.rs`: `PlaybackResources` RAII lifecycle, `0o700` `/tmp` runtime fallback dir for the Lua adapter, and `Command::pre_exec` clearing `FD_CLOEXEC` only for the `mpv` child.
- `src/playback/report.rs`: `TrickplayController` inside `report_loop()`, publishing lazy `jellyfin-trickplay-info` metadata with 0 tiles fetched at startup, fetching the hovered cursor tile first on demand, prefetching neighbor tiles asynchronously after acknowledgement, sending `jellyfin-trickplay-clear` on episode transitions while preserving `TrickplayTileCache`, and managing `publish_or_queue` / `acknowledge`.
- `src/playback/ipc.rs`: typed outbound commands and inbound trickplay events.
- `src/playback/thumbfast.lua`: per-process `uosc`/`thumbfast` adapter.

## Data Flow

1. `prepare_item_playback_with()` selects any manifest already present on the item (or marks `trickplay_pending` for lazy background lookup in `report_loop()` without blocking `mpv` launch).
2. `prepare_runtime_artifacts_with_trickplay()` writes `thumbfast.lua` under `$XDG_RUNTIME_DIR` (or a `0o700` `/tmp` fallback) and creates two anonymous `memfd` buffers with `MFD_CLOEXEC`, clearing `FD_CLOEXEC` only in `mpv`'s `pre_exec`.
3. On startup (and episode load), `report_loop()` sends `jellyfin-trickplay-info` with **0 trickplay tile bytes fetched**. `thumbfast.lua` advertises `available = true` to `uosc` from the metadata alone.
4. On the first seekbar hover (`thumb` when `count == 0` or out of window), Lua records the pending hover coordinates and emits `jellyfin-trickplay-need seconds`. Rust plans `window_plan(..., false)` for **only the 1 cursor tile** (checking in-memory LRU → account-scoped `CacheScope` disk cache → HTTP, persisting compressed JPEGs to disk), decodes directly into the inactive `MAP_SHARED`-mapped `memfd` via parallel `zune-jpeg` `spawn_blocking` workers (`stride = width * 4` BGRA), and publishes `jellyfin-trickplay-window`.
5. Lua draws the pending hover immediately via `overlay-add` and replies `jellyfin-trickplay-ready @fd`. Rust unlocks the inactive `memfd` for zero-page-fault reuse (releasing unused mappings on episode transitions and drop) and asynchronously prefetches the neighbor tile (`window_plan(..., true)`, reusing the hovered tile's decoded bytes directly between `memfd` mappings).
6. While scrubbing inside the window's `[safe_first, safe_last]` interior, Lua renders straight from `memfd` with **0 recenter requests and 0 window rebuilds**. Approaching an exposed edge sends one edge-recenter request to shift tile-aligned, reusing overlapping decoded frames directly between `memfd` mappings. Newer cursor requests abort prior async jobs, cooperatively cancel in-flight JPEG decodes, and increment the generation.
7. Episode transitions send `jellyfin-trickplay-clear` (and `jellyfin-trickplay-info` for the new episode) while preserving `TrickplayTileCache`. Dropping `PlaybackResources` or exiting `report_loop()` drops `TrickplayBuffers`, reaps `mpv`, and removes the temporary adapter directory.

## Windowing & Memory

Authoritative constants live at the top of `src/playback/trickplay.rs`:

- `TRICKPLAY_WINDOW_BYTES`: 50 MiB ceiling for one decoded window (at most two `MAP_SHARED` `memfd` slots plus compressed tile cache; no duplicate 50 MiB Rust heap copy).
- `TRICKPLAY_MAX_WINDOW_TILES`: up to 3 contiguous tiles (2 tiles = 200 frames ≈ 44 MiB for standard 320×180 10×10 mosaics).
- `TRICKPLAY_TILE_CACHE_SIZE`: max 16 compressed mosaics in memory.
- `TRICKPLAY_TILE_CACHE_BYTES`: max 8 MiB compressed data in memory (plus account-scoped compressed JPEG persistence under `$XDG_CACHE_HOME/plenka/trickplay/<account_hash>/`).

`window_plan(..., false)` loads only the 1 hovered mosaic tile for 1-RTT first preview; `window_plan(..., true)` pairs tile-aligned windows with an interior `[safe_first, safe_last]` zone (`edge_margin = frames_per_tile / 4`) so interior scrubbing never thrashes window rebuilds.

## IPC Protocol

Rust → Lua (`MpvCommand::ScriptMessageTo`):

```text
jellyfin-trickplay-info interval_ms width height total frames_per_tile
jellyfin-trickplay-window count interval_ms width height @fd first total safe_first safe_last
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
