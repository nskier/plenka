use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures::{stream, StreamExt};
use gdk_pixbuf::prelude::*;
use tokio::sync::mpsc;

use crate::api::{models::TrickplayInfo, Api, Session};
use crate::ui::cache::{self, CacheScope};

use super::ipc;

pub const TRICKPLAY_WINDOW_BYTES: usize = 50 * 1024 * 1024;
pub const TRICKPLAY_MAX_WINDOW_TILES: i64 = 3;
pub const TRICKPLAY_TILE_CACHE_SIZE: usize = 4;
pub const TRICKPLAY_TILE_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct TrickplayWindow {
    pub data: Arc<Vec<u8>>,
    pub first: i64,
    pub count: i64,
    pub total: i64,
    pub interval: i64,
    pub width: i64,
    pub height: i64,
    pub safe_first: i64,
    pub safe_last: i64,
    pub frames_per_tile: i64,
}

#[derive(Clone, Debug)]
pub struct TrickplayTarget {
    pub item_id: String,
    pub media_source_id: String,
    pub info: TrickplayInfo,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrickplayTileKey {
    pub item_id: String,
    pub media_source_id: String,
    pub width: i64,
    pub tile_index: i64,
}

#[derive(Default)]
pub struct TrickplayTileCache {
    entries: VecDeque<(TrickplayTileKey, Arc<Vec<u8>>)>,
}

impl TrickplayTileCache {
    pub fn get(&mut self, key: &TrickplayTileKey) -> Option<Arc<Vec<u8>>> {
        let position = self.entries.iter().position(|(cached, _)| cached == key)?;
        let entry = self.entries.remove(position)?;
        let data = entry.1.clone();
        self.entries.push_back(entry);
        Some(data)
    }

    pub fn insert(&mut self, key: TrickplayTileKey, data: Arc<Vec<u8>>) {
        if data.len() > TRICKPLAY_TILE_CACHE_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(cached, _)| cached == &key) {
            self.entries.remove(pos);
        }
        while self.entries.len() >= TRICKPLAY_TILE_CACHE_SIZE
            || self
                .entries
                .iter()
                .map(|(_, data)| data.len())
                .sum::<usize>()
                .saturating_add(data.len())
                > TRICKPLAY_TILE_CACHE_BYTES
        {
            if self.entries.pop_front().is_none() {
                break;
            }
        }
        self.entries.push_back((key, data));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrickplayGeometry {
    pub width: i64,
    pub height: i64,
    pub tile_width: i64,
    pub tile_height: i64,
    pub interval: i64,
    pub total: i64,
    pub frame_bytes: usize,
    pub frames_per_tile: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrickplayWindowPlan {
    pub first: i64,
    pub count: i64,
    pub first_tile: i64,
    pub last_tile: i64,
    pub safe_first: i64,
    pub safe_last: i64,
}

pub fn trickplay_geometry(info: &TrickplayInfo) -> Result<TrickplayGeometry> {
    let width = info.width.context("trickplay width is missing")?;
    let height = info.height.context("trickplay height is missing")?;
    let tile_width = info.tile_width.context("trickplay tile width is missing")?;
    let tile_height = info
        .tile_height
        .context("trickplay tile height is missing")?;
    let interval = info.interval.context("trickplay interval is missing")?;
    if width <= 0 || height <= 0 || tile_width <= 0 || tile_height <= 0 || interval <= 0 {
        return Err(anyhow!("invalid trickplay dimensions"));
    }
    let frames_per_tile = tile_width
        .checked_mul(tile_height)
        .context("trickplay tile grid overflow")?;
    let total = info
        .thumbnail_count
        .or_else(|| {
            info.tile_count
                .and_then(|count| count.checked_mul(frames_per_tile))
        })
        .context("trickplay thumbnail count is missing")?;
    if total <= 0 {
        return Err(anyhow!("invalid trickplay dimensions"));
    }
    let frame_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|pixels| pixels.checked_mul(4))
        .context("invalid trickplay frame size")?;

    Ok(TrickplayGeometry {
        width,
        height,
        tile_width,
        tile_height,
        interval,
        total,
        frame_bytes,
        frames_per_tile,
    })
}

fn compute_safe_range(first: i64, count: i64, total: i64, frames_per_tile: i64) -> (i64, i64) {
    let last = (first + count - 1).max(first);
    let edge_margin = if count < 4 {
        0
    } else {
        (frames_per_tile / 4).clamp(1, count / 4)
    };
    let safe_first = if first <= 0 {
        0
    } else {
        (first + edge_margin).min(last)
    };
    let safe_last = if first + count >= total {
        (total - 1).max(safe_first)
    } else {
        (last - edge_margin).max(safe_first)
    };
    (safe_first, safe_last)
}

/// Plan either a minimal 1-tile window (`expanded == false`) for 1-RTT first
/// hover or a tile-aligned sliding window (`expanded == true`) with an interior
/// safe zone to avoid rebuilding the memfd on small scrub steps.
pub fn window_plan(
    geometry: TrickplayGeometry,
    seconds: f64,
    expanded: bool,
) -> TrickplayWindowPlan {
    let center =
        ((seconds.max(0.0) * 1000.0) as i64 / geometry.interval).clamp(0, geometry.total - 1);
    let max_frames = (TRICKPLAY_WINDOW_BYTES / geometry.frame_bytes).max(1) as i64;
    let cursor_tile = center / geometry.frames_per_tile;
    let (first_tile, last_tile, first, count) =
        if !expanded || geometry.frames_per_tile > max_frames {
            let start = cursor_tile * geometry.frames_per_tile;
            let len = geometry.frames_per_tile.min(geometry.total - start);
            let count = len.min(max_frames);
            let first = if len <= max_frames {
                start
            } else {
                (center - count / 2).clamp(start, start + len - count)
            };
            (cursor_tile, cursor_tile, first, count)
        } else {
            let total_tiles =
                (geometry.total + geometry.frames_per_tile - 1) / geometry.frames_per_tile;
            let tiles = (max_frames / geometry.frames_per_tile)
                .clamp(1, TRICKPLAY_MAX_WINDOW_TILES)
                .min(total_tiles);
            let first_tile = match tiles {
                1 => cursor_tile,
                2 if (center - cursor_tile * geometry.frames_per_tile) * 2
                    < geometry.frames_per_tile =>
                {
                    (cursor_tile - 1).clamp(0, total_tiles - 2)
                }
                2 => cursor_tile.clamp(0, total_tiles - 2),
                _ => (cursor_tile - tiles / 2).clamp(0, total_tiles - tiles),
            };
            let first = first_tile * geometry.frames_per_tile;
            let count = (tiles * geometry.frames_per_tile).min(geometry.total - first);
            (first_tile, first_tile + tiles - 1, first, count)
        };
    let (safe_first, safe_last) =
        compute_safe_range(first, count, geometry.total, geometry.frames_per_tile);
    TrickplayWindowPlan {
        first,
        count,
        first_tile,
        last_tile,
        safe_first,
        safe_last,
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::CString;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};

    use anyhow::{anyhow, Context, Result};
    use tokio::sync::mpsc;

    use super::{ipc, TrickplayWindow};

    pub struct TrickplayBuffers {
        pub(crate) files: [std::fs::File; 2],
        pub(crate) active: Option<usize>,
        pub(crate) awaiting_ack_fd: Option<i32>,
        pub(crate) queued: Option<TrickplayWindow>,
    }

    impl TrickplayBuffers {
        pub fn raw_fds(&self) -> [RawFd; 2] {
            [self.files[0].as_raw_fd(), self.files[1].as_raw_fd()]
        }

        pub fn clear_queued(&mut self) {
            self.queued = None;
        }

        #[cfg(test)]
        pub fn is_awaiting_ack(&self) -> bool {
            self.awaiting_ack_fd.is_some()
        }

        #[cfg(test)]
        pub fn has_queued(&self) -> bool {
            self.queued.is_some()
        }

        /// Publish a trickplay window into the inactive `memfd`, or queue it if
        /// the previous window has not yet been acknowledged by Lua.
        ///
        /// Returns `Ok(true)` when published immediately, `Ok(false)` when queued.
        pub async fn publish_or_queue(
            &mut self,
            commands: &mpsc::Sender<ipc::MpvCommand>,
            window: TrickplayWindow,
        ) -> Result<bool> {
            if self.awaiting_ack_fd.is_some() {
                self.queued = Some(window);
                return Ok(false);
            }
            let index = self.active.map_or(0, |active| 1 - active);
            let mut file = self.files[index]
                .try_clone()
                .context("cloning trickplay buffer handle")?;
            let target_fd = self.files[index].as_raw_fd();
            let data = window.data.clone();
            tokio::task::spawn_blocking(move || {
                file.set_len(data.len() as u64)?;
                file.seek(SeekFrom::Start(0))?;
                file.write_all(&data)?;
                Ok::<(), std::io::Error>(())
            })
            .await
            .context("joining trickplay buffer writer")?
            .context("writing trickplay buffer")?;

            self.active = Some(index);
            self.awaiting_ack_fd = Some(target_fd);

            let command = ipc::MpvCommand::ScriptMessageTo {
                target: "thumbfast".into(),
                args: vec![
                    "jellyfin-trickplay-window".to_string(),
                    window.count.to_string(),
                    window.interval.to_string(),
                    window.width.to_string(),
                    window.height.to_string(),
                    format!("@{target_fd}"),
                    window.first.to_string(),
                    window.total.to_string(),
                    window.safe_first.to_string(),
                    window.safe_last.to_string(),
                ],
            };
            if commands.send(command).await.is_err() {
                self.awaiting_ack_fd = None;
                return Err(anyhow!("mpv IPC command channel closed"));
            }
            Ok(true)
        }

        /// Acknowledge `jellyfin-trickplay-ready` for `active_fd`, release the
        /// inactive buffer, and return any queued window waiting for publication.
        pub async fn acknowledge(&mut self, active_fd: i32) -> Option<TrickplayWindow> {
            let active = self.active?;
            if self.files[active].as_raw_fd() != active_fd {
                return None;
            }
            if self.awaiting_ack_fd == Some(active_fd) {
                self.awaiting_ack_fd = None;
            }
            if let Ok(other) = self.files[1 - active].try_clone() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = other.set_len(0);
                })
                .await;
            }
            self.queued.take()
        }
    }

    pub fn create_trickplay_buffers() -> Result<Option<TrickplayBuffers>> {
        fn create(name: &str) -> Result<std::fs::File> {
            let name = CString::new(name)?;
            // Create with MFD_CLOEXEC so unrelated child processes never inherit
            // these descriptors; `process.rs` clears FD_CLOEXEC only for mpv.
            let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error())
                    .context("creating trickplay memory buffer");
            }
            Ok(unsafe { std::fs::File::from_raw_fd(fd) })
        }

        Ok(Some(TrickplayBuffers {
            files: [
                create("jellyfin-trickplay-a")?,
                create("jellyfin-trickplay-b")?,
            ],
            active: None,
            awaiting_ack_fd: None,
            queued: None,
        }))
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use anyhow::Result;
    use tokio::sync::mpsc;

    use super::{ipc, TrickplayWindow};

    pub struct TrickplayBuffers;

    impl TrickplayBuffers {
        pub fn clear_queued(&mut self) {}

        pub async fn publish_or_queue(
            &mut self,
            _commands: &mpsc::Sender<ipc::MpvCommand>,
            _window: TrickplayWindow,
        ) -> Result<bool> {
            Ok(false)
        }

        pub async fn acknowledge(&mut self, _active_fd: i32) -> Option<TrickplayWindow> {
            None
        }
    }

    pub fn create_trickplay_buffers() -> Result<Option<TrickplayBuffers>> {
        Ok(None)
    }
}

pub use platform::{create_trickplay_buffers, TrickplayBuffers};

pub async fn send_trickplay_clear(commands: &mpsc::Sender<ipc::MpvCommand>) {
    let _ = commands
        .send(ipc::MpvCommand::ScriptMessageTo {
            target: "thumbfast".into(),
            args: vec!["jellyfin-trickplay-clear".into()],
        })
        .await;
}

/// Publish trickplay metadata to `thumbfast.lua` so `uosc` knows seek previews
/// are available without downloading or decoding any mosaic tiles at startup.
pub async fn send_trickplay_info(
    commands: &mpsc::Sender<ipc::MpvCommand>,
    info: &TrickplayInfo,
) -> Result<()> {
    let geometry = trickplay_geometry(info)?;
    let _ = commands
        .send(ipc::MpvCommand::ScriptMessageTo {
            target: "thumbfast".into(),
            args: vec![
                "jellyfin-trickplay-info".to_string(),
                geometry.interval.to_string(),
                geometry.width.to_string(),
                geometry.height.to_string(),
                geometry.total.to_string(),
                geometry.frames_per_tile.to_string(),
            ],
        })
        .await;
    Ok(())
}

/// Fetch a compressed trickplay JPEG tile via account-scoped disk cache
/// (`CacheScope`, `"trickplay"` namespace) before falling back to HTTP.
pub async fn fetch_cached_tile_bytes(
    api: &Api,
    session: &Session,
    session_generation: u64,
    item_id: &str,
    media_source_id: &str,
    width: i64,
    tile_index: i64,
) -> Result<Vec<u8>> {
    let scope = CacheScope::from_session(session);
    let width_key = width.to_string();
    let tile_key = tile_index.to_string();
    let key_parts = [
        item_id,
        media_source_id,
        width_key.as_str(),
        tile_key.as_str(),
    ];
    if let Some(scope) = scope.as_ref() {
        if let Some(bytes) = cache::read_bytes(scope, "trickplay", &key_parts, "jpg").await {
            return Ok(bytes);
        }
    }
    let path = Api::trickplay_tile_path(item_id, media_source_id, width, tile_index);
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        api.get_bytes_with(session, session_generation, &path),
    )
    .await
    .context("timed out fetching trickplay tile")?
    .context("fetching trickplay tile")?;
    if let Some(scope) = scope.as_ref() {
        cache::write_bytes(scope, "trickplay", &key_parts, "jpg", bytes.clone()).await;
    }
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
pub async fn build_trickplay_window_for_plan(
    api: &Api,
    session: &Session,
    session_generation: u64,
    target: &TrickplayTarget,
    geometry: TrickplayGeometry,
    plan: TrickplayWindowPlan,
    previous: Option<&TrickplayWindow>,
    tile_cache: &Arc<tokio::sync::Mutex<TrickplayTileCache>>,
) -> Result<TrickplayWindow> {
    let TrickplayGeometry {
        width,
        height,
        tile_width: _,
        tile_height: _,
        interval,
        total,
        frame_bytes,
        frames_per_tile,
    } = geometry;
    let TrickplayWindowPlan {
        first,
        count,
        first_tile,
        last_tile,
        safe_first,
        safe_last,
    } = plan;
    let output_bytes = usize::try_from(count)
        .ok()
        .and_then(|c| c.checked_mul(frame_bytes))
        .context("trickplay window buffer overflow")?;
    let mut output = vec![0_u8; output_bytes];
    let overlap = previous.and_then(|previous| {
        let start = first.max(previous.first);
        let end = (first + count).min(previous.first + previous.count);
        (start < end).then_some((start, end, previous))
    });
    if let Some((start, end, previous)) = overlap {
        if previous.frame_bytes_matches(frame_bytes) {
            let source_start = (start - previous.first) as usize * frame_bytes;
            let source_end = (end - previous.first) as usize * frame_bytes;
            let target_start = (start - first) as usize * frame_bytes;
            if source_end <= previous.data.len()
                && target_start + (source_end - source_start) <= output.len()
            {
                output[target_start..target_start + source_end - source_start]
                    .copy_from_slice(&previous.data[source_start..source_end]);
            }
        }
    }
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .context("trickplay row size overflow")?;
    let mut row_data = vec![0_u8; row_bytes];
    let needed_tiles = (first_tile..=last_tile).filter(|tile_index| {
        let tile_start = tile_index * frames_per_tile;
        let tile_end = tile_start + frames_per_tile;
        overlap.is_none_or(|(start, end, _)| tile_start < start || tile_end > end)
    });
    let item_id = &target.item_id;
    let media_source_id = &target.media_source_id;
    let mut tiles = stream::iter(needed_tiles)
        .map(|tile_index| {
            let tile_cache = tile_cache.clone();
            let key = TrickplayTileKey {
                item_id: item_id.clone(),
                media_source_id: media_source_id.clone(),
                width,
                tile_index,
            };
            async move {
                if let Some(tile) = tile_cache.lock().await.get(&key) {
                    return Ok((tile_index, tile));
                }
                let bytes = fetch_cached_tile_bytes(
                    api,
                    session,
                    session_generation,
                    &key.item_id,
                    &key.media_source_id,
                    width,
                    tile_index,
                )
                .await?;
                let tile = Arc::new(bytes);
                tile_cache.lock().await.insert(key, tile.clone());
                Ok::<_, anyhow::Error>((tile_index, tile))
            }
        })
        .buffered(2);

    let mut downloaded = Vec::new();
    while let Some(tile) = tiles.next().await {
        downloaded.push(tile?);
    }
    let overlap = overlap.map(|(start, end, _)| (start, end));
    output = tokio::task::spawn_blocking(move || {
        for (tile_index, tile) in downloaded {
            decode_trickplay_tile(
                &tile,
                tile_index,
                geometry,
                first,
                count,
                overlap,
                &mut row_data,
                &mut output,
            )?;
        }
        Ok::<_, anyhow::Error>(output)
    })
    .await
    .context("joining trickplay decoder")??;
    Ok(TrickplayWindow {
        data: Arc::new(output),
        first,
        count,
        total,
        interval,
        width,
        height,
        safe_first,
        safe_last,
        frames_per_tile,
    })
}

impl TrickplayWindow {
    pub fn covers(&self, seconds: f64) -> bool {
        if self.interval <= 0 || self.total <= 0 {
            return false;
        }
        let frame = ((seconds.max(0.0) * 1000.0) as i64 / self.interval).clamp(0, self.total - 1);
        frame >= self.first && frame < self.first + self.count
    }

    fn frame_bytes_matches(&self, frame_bytes: usize) -> bool {
        usize::try_from(self.width)
            .ok()
            .and_then(|w| {
                usize::try_from(self.height)
                    .ok()
                    .and_then(|h| w.checked_mul(h))
            })
            .and_then(|p| p.checked_mul(4))
            == Some(frame_bytes)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn decode_trickplay_tile(
    tile: &[u8],
    tile_index: i64,
    geometry: TrickplayGeometry,
    first: i64,
    count: i64,
    overlap: Option<(i64, i64)>,
    row_data: &mut [u8],
    output: &mut [u8],
) -> Result<()> {
    let loader = gdk_pixbuf::PixbufLoader::new();
    loader.write(tile).context("decoding trickplay tile")?;
    loader.close().context("finishing trickplay tile decode")?;
    let pixbuf = loader.pixbuf().context("decoded trickplay tile is empty")?;
    pixbuf_to_bgra(
        &pixbuf, tile_index, geometry, first, count, overlap, row_data, output,
    )
}

#[allow(clippy::too_many_arguments)]
fn pixbuf_to_bgra(
    pixbuf: &gdk_pixbuf::Pixbuf,
    tile_index: i64,
    geometry: TrickplayGeometry,
    first: i64,
    count: i64,
    overlap: Option<(i64, i64)>,
    row_data: &mut [u8],
    output: &mut [u8],
) -> Result<()> {
    let expected_w = i32::try_from(geometry.width)
        .ok()
        .and_then(|w| i32::try_from(geometry.tile_width).ok()?.checked_mul(w))
        .context("trickplay mosaic width overflow")?;
    let expected_h = i32::try_from(geometry.height)
        .ok()
        .and_then(|h| i32::try_from(geometry.tile_height).ok()?.checked_mul(h))
        .context("trickplay mosaic height overflow")?;
    if pixbuf.width() != expected_w || pixbuf.height() != expected_h {
        return Err(anyhow!("trickplay tile dimensions do not match manifest"));
    }
    let channels = usize::try_from(pixbuf.n_channels())
        .ok()
        .filter(|&c| c > 0)
        .context("unsupported trickplay channel count")?;
    let stride = usize::try_from(pixbuf.rowstride()).context("invalid trickplay rowstride")?;
    let pixels = pixbuf.read_pixel_bytes();
    let pixels = pixels.as_ref();
    let frame_w = geometry.width as usize;
    let row_src_len = frame_w
        .checked_mul(channels)
        .context("trickplay row source overflow")?;
    let row_dst_len = frame_w
        .checked_mul(4)
        .context("trickplay row target overflow")?;
    copy_pixels_to_bgra(
        pixels,
        channels,
        stride,
        geometry,
        tile_index,
        first,
        count,
        overlap,
        row_data,
        output,
        row_src_len,
        row_dst_len,
    )
}

#[allow(clippy::too_many_arguments)]
fn copy_pixels_to_bgra(
    pixels: &[u8],
    channels: usize,
    stride: usize,
    geometry: TrickplayGeometry,
    tile_index: i64,
    first: i64,
    count: i64,
    overlap: Option<(i64, i64)>,
    row_data: &mut [u8],
    output: &mut [u8],
    row_src_len: usize,
    row_dst_len: usize,
) -> Result<()> {
    if channels == 0 {
        return Err(anyhow!("unsupported trickplay channel count"));
    }
    let frame_h = geometry.height as usize;
    if row_data.len() != row_dst_len {
        return Err(anyhow!("trickplay row buffer size mismatch"));
    }

    for tile_y in 0..geometry.tile_height {
        for tile_x in 0..geometry.tile_width {
            let absolute =
                tile_index * geometry.frames_per_tile + tile_y * geometry.tile_width + tile_x;
            if absolute < first || absolute >= first + count {
                continue;
            }
            if overlap.is_some_and(|(start, end)| absolute >= start && absolute < end) {
                continue;
            }
            let frame_offset = (absolute - first) as usize * geometry.frame_bytes;
            for row_index in 0..frame_h {
                let y = tile_y as usize * frame_h + row_index;
                let x_bytes = tile_x as usize * row_src_len;
                let start = y
                    .checked_mul(stride)
                    .and_then(|row_off| row_off.checked_add(x_bytes))
                    .context("trickplay pixel offset overflow")?;
                let end = start
                    .checked_add(row_src_len)
                    .context("trickplay pixel range overflow")?;
                let source = pixels
                    .get(start..end)
                    .context("trickplay pixbuf buffer truncated")?;
                for (target, pixel) in row_data
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(source.chunks_exact(channels))
                {
                    let bgra = match channels {
                        1 => [pixel[0], pixel[0], pixel[0], 255],
                        2 => [pixel[0], pixel[0], pixel[0], pixel[1]],
                        3 => [pixel[2], pixel[1], pixel[0], 255],
                        _ => [pixel[2], pixel[1], pixel[0], pixel[3]],
                    };
                    *target = bgra;
                }
                let target_start = frame_offset + row_index * row_dst_len;
                let target_end = target_start + row_dst_len;
                let dst = output
                    .get_mut(target_start..target_end)
                    .context("trickplay output buffer overflow")?;
                dst.copy_from_slice(row_data);
            }
        }
    }
    Ok(())
}

pub struct TrickplayFetchRequest {
    pub api: Api,
    pub session: Session,
    pub session_generation: u64,
    pub target: TrickplayTarget,
    pub geometry: TrickplayGeometry,
    pub plan: TrickplayWindowPlan,
    pub previous: Option<TrickplayWindow>,
    pub tile_cache: Arc<tokio::sync::Mutex<TrickplayTileCache>>,
    pub debounce: bool,
}

pub fn fetch_trickplay_window(
    req: TrickplayFetchRequest,
) -> tokio::task::JoinHandle<Result<TrickplayWindow>> {
    tokio::spawn(async move {
        if req.debounce {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        build_trickplay_window_for_plan(
            &req.api,
            &req.session,
            req.session_generation,
            &req.target,
            req.geometry,
            req.plan,
            req.previous.as_ref(),
            &req.tile_cache,
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;

    const GRAYSCALE_4X4_JPEG: &[u8] = &[
        255, 216, 255, 224, 0, 16, 74, 70, 73, 70, 0, 1, 1, 0, 0, 1, 0, 1, 0, 0, 255, 219, 0, 67,
        0, 3, 2, 2, 3, 2, 2, 3, 3, 3, 3, 4, 3, 3, 4, 5, 8, 5, 5, 4, 4, 5, 10, 7, 7, 6, 8, 12, 10,
        12, 12, 11, 10, 11, 11, 13, 14, 18, 16, 13, 14, 17, 14, 11, 11, 16, 22, 16, 17, 19, 20, 21,
        21, 21, 12, 15, 23, 24, 22, 20, 24, 18, 20, 21, 20, 255, 192, 0, 11, 8, 0, 4, 0, 4, 1, 1,
        17, 0, 255, 196, 0, 31, 0, 0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4,
        5, 6, 7, 8, 9, 10, 11, 255, 196, 0, 181, 16, 0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1,
        125, 1, 2, 3, 0, 4, 17, 5, 18, 33, 49, 65, 6, 19, 81, 97, 7, 34, 113, 20, 50, 129, 145,
        161, 8, 35, 66, 177, 193, 21, 82, 209, 240, 36, 51, 98, 114, 130, 9, 10, 22, 23, 24, 25,
        26, 37, 38, 39, 40, 41, 42, 52, 53, 54, 55, 56, 57, 58, 67, 68, 69, 70, 71, 72, 73, 74, 83,
        84, 85, 86, 87, 88, 89, 90, 99, 100, 101, 102, 103, 104, 105, 106, 115, 116, 117, 118, 119,
        120, 121, 122, 131, 132, 133, 134, 135, 136, 137, 138, 146, 147, 148, 149, 150, 151, 152,
        153, 154, 162, 163, 164, 165, 166, 167, 168, 169, 170, 178, 179, 180, 181, 182, 183, 184,
        185, 186, 194, 195, 196, 197, 198, 199, 200, 201, 202, 210, 211, 212, 213, 214, 215, 216,
        217, 218, 225, 226, 227, 228, 229, 230, 231, 232, 233, 234, 241, 242, 243, 244, 245, 246,
        247, 248, 249, 250, 255, 218, 0, 8, 1, 1, 0, 0, 63, 0, 43, 255, 217,
    ];

    fn sample_window(first: i64, count: i64, byte: u8) -> TrickplayWindow {
        TrickplayWindow {
            data: Arc::new(vec![byte; 32]),
            first,
            count,
            total: 100,
            interval: 10_000,
            width: 320,
            height: 180,
            safe_first: first,
            safe_last: (first + count - 1).max(first),
            frames_per_tile: 100,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trickplay_buffers_are_anonymous_memory_with_cloexec() {
        let buffers = create_trickplay_buffers().unwrap().unwrap();
        for file in &buffers.files {
            let fd = file.as_raw_fd();
            let target = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
            assert!(target
                .to_string_lossy()
                .contains("memfd:jellyfin-trickplay"));
            assert!(target.to_string_lossy().contains("(deleted)"));
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_ne!(
                flags & libc::FD_CLOEXEC,
                0,
                "memfd must default to FD_CLOEXEC"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn trickplay_acknowledgement_releases_only_the_old_buffer() {
        let mut buffers = create_trickplay_buffers().unwrap().unwrap();
        buffers.files[0].set_len(16).unwrap();
        buffers.files[1].set_len(16).unwrap();
        buffers.active = Some(1);
        let active_fd = buffers.files[1].as_raw_fd();

        assert!(buffers.acknowledge(active_fd).await.is_none());

        assert_eq!(buffers.files[0].metadata().unwrap().len(), 0);
        assert_eq!(buffers.files[1].metadata().unwrap().len(), 16);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn double_buffer_ack_gating_queues_latest_window_until_ready() {
        let mut buffers = create_trickplay_buffers().unwrap().unwrap();
        let (tx, mut rx) = mpsc::channel(8);

        let w1 = sample_window(0, 10, 1);
        assert!(buffers.publish_or_queue(&tx, w1).await.unwrap());
        assert!(buffers.is_awaiting_ack());
        let fd0 = buffers.files[0].as_raw_fd();
        let cmd1 = rx.recv().await.unwrap();
        match cmd1 {
            ipc::MpvCommand::ScriptMessageTo { args, .. } => {
                assert_eq!(args[0], "jellyfin-trickplay-window");
                assert_eq!(args[5], format!("@{fd0}"));
            }
            _ => panic!("expected window command"),
        }

        // While awaiting ack on fd0, newer windows must queue without touching buffer 1.
        assert!(!buffers
            .publish_or_queue(&tx, sample_window(10, 10, 2))
            .await
            .unwrap());
        assert!(!buffers
            .publish_or_queue(&tx, sample_window(20, 10, 3))
            .await
            .unwrap());
        assert!(buffers.has_queued());
        assert_eq!(buffers.files[1].metadata().unwrap().len(), 0);
        assert!(rx.try_recv().is_err());

        // Acking fd0 clears awaiting_ack and returns only the latest queued window (first=20).
        let queued = buffers.acknowledge(fd0).await.unwrap();
        assert_eq!(queued.first, 20);
        assert!(!buffers.is_awaiting_ack());

        assert!(buffers.publish_or_queue(&tx, queued).await.unwrap());
        let fd1 = buffers.files[1].as_raw_fd();
        let cmd2 = rx.recv().await.unwrap();
        match cmd2 {
            ipc::MpvCommand::ScriptMessageTo { args, .. } => {
                assert_eq!(args[5], format!("@{fd1}"));
                assert_eq!(args[6], "20");
            }
            _ => panic!("expected second window command"),
        }
    }

    #[tokio::test]
    async fn send_trickplay_clear_emits_script_message() {
        let (tx, mut rx) = mpsc::channel(2);
        send_trickplay_clear(&tx).await;
        match rx.recv().await.unwrap() {
            ipc::MpvCommand::ScriptMessageTo { target, args } => {
                assert_eq!(target, "thumbfast");
                assert_eq!(args, vec!["jellyfin-trickplay-clear"]);
            }
            _ => panic!("expected clear command"),
        }
    }

    #[test]
    fn trickplay_geometry_rejects_zero_or_negative_interval_and_overflow() {
        let base = TrickplayInfo {
            width: Some(320),
            height: Some(180),
            interval: Some(10_000),
            tile_width: Some(10),
            tile_height: Some(10),
            tile_count: Some(2),
            thumbnail_count: Some(100),
            bandwidth: None,
        };
        assert!(trickplay_geometry(&TrickplayInfo {
            interval: Some(0),
            ..base.clone()
        })
        .is_err());
        assert!(trickplay_geometry(&TrickplayInfo {
            interval: Some(-1),
            ..base.clone()
        })
        .is_err());
        assert!(trickplay_geometry(&TrickplayInfo {
            tile_width: Some(i64::MAX),
            tile_height: Some(2),
            ..base
        })
        .is_err());
    }

    #[test]
    fn decode_trickplay_tile_handles_grayscale_image_and_1ch_pixels_safely() {
        let geometry = trickplay_geometry(&TrickplayInfo {
            width: Some(2),
            height: Some(2),
            interval: Some(10_000),
            tile_width: Some(2),
            tile_height: Some(2),
            tile_count: Some(1),
            thumbnail_count: Some(4),
            bandwidth: None,
        })
        .unwrap();
        let mut row_data = vec![0_u8; 2 * 4];
        let mut output = vec![0_u8; 4 * geometry.frame_bytes];

        decode_trickplay_tile(
            GRAYSCALE_4X4_JPEG,
            0,
            geometry,
            0,
            4,
            None,
            &mut row_data,
            &mut output,
        )
        .unwrap();
        assert!(output.iter().any(|&b| b != 0));

        // Directly verify 1-channel pixel conversion does not panic on pixel[2].
        let one_channel_mosaic = vec![42_u8; 16];
        let mut out_1ch = vec![0_u8; 4 * geometry.frame_bytes];
        copy_pixels_to_bgra(
            &one_channel_mosaic,
            1,
            4,
            geometry,
            0,
            0,
            4,
            None,
            &mut row_data,
            &mut out_1ch,
            2,
            8,
        )
        .unwrap();
        assert_eq!(&out_1ch[..4], &[42, 42, 42, 255]);
    }

    #[test]
    fn trickplay_window_tracks_cursor_microbatches() {
        let window = sample_window(20, 50, 0);
        assert!(window.covers(200.0) && window.covers(690.0) && !window.covers(700.0));
    }

    #[test]
    fn trickplay_tile_cache_obeys_its_memory_limit() {
        let mut cache = TrickplayTileCache::default();
        let key = |tile_index: i64| TrickplayTileKey {
            item_id: "item-1".into(),
            media_source_id: "src-1".into(),
            width: 320,
            tile_index,
        };
        cache.insert(key(1), Arc::new(vec![0; 3 * 1024 * 1024]));
        cache.insert(key(2), Arc::new(vec![0; 3 * 1024 * 1024]));
        cache.insert(key(3), Arc::new(vec![0; 3 * 1024 * 1024]));

        assert!(cache.get(&key(1)).is_none());
        assert!(cache.get(&key(2)).is_some());
        assert!(cache.get(&key(3)).is_some());
    }

    #[test]
    fn trickplay_single_tile_and_expanded_windows_avoid_thrashing_and_clamp_edges() {
        let info = |tile_count, thumbnail_count| TrickplayInfo {
            width: Some(320),
            height: Some(180),
            interval: Some(10_000),
            tile_width: Some(10),
            tile_height: Some(10),
            tile_count: Some(tile_count),
            thumbnail_count: Some(thumbnail_count),
            bandwidth: None,
        };
        let geom = trickplay_geometry(&info(10, 1_000)).unwrap();
        let single = window_plan(geom, 2_250.0, false);
        assert_eq!(
            (
                single.first_tile,
                single.last_tile,
                single.first,
                single.count
            ),
            (2, 2, 200, 100)
        );
        let right = window_plan(geom, 1_750.0, true);
        assert_eq!(
            (right.first, right.count, right.safe_first, right.safe_last),
            (100, 200, 125, 274)
        );
        assert!(right.count as usize * geom.frame_bytes <= TRICKPLAY_WINDOW_BYTES);
        let left = window_plan(geom, 1_240.0, true);
        assert_eq!((left.first, left.count), (0, 200));
        assert!(124 >= left.safe_first && 124 <= left.safe_last);

        let short = trickplay_geometry(&info(2, 123)).unwrap();
        let start = window_plan(short, 0.0, true);
        assert_eq!(
            (start.first, start.count, start.safe_first, start.safe_last),
            (0, 123, 0, 122)
        );
        assert_eq!(window_plan(short, 100_000.0, true).safe_last, 122);
    }

    #[tokio::test]
    async fn trickplay_tiles_persist_to_account_scoped_disk_cache_and_isolate_accounts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let item_id = format!("tp-disk-{}", std::process::id());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetches_srv = fetches.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let _ = crate::api::session_contract_tests::read_request(&mut s).await;
                fetches_srv.fetch_add(1, Ordering::SeqCst);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    GRAYSCALE_4X4_JPEG.len()
                );
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(GRAYSCALE_4X4_JPEG).await;
            }
        });

        let (api, _) = Api::new(crate::api::Client::new(&base, "device".into()));
        let mut session_a = api.snapshot();
        session_a.user_id = Some("alice".into());
        session_a.token = Some("secret-alice-token".into());
        api.set_session(session_a.clone());
        let gen_a = api.generation();
        let path_a = CacheScope::from_session(&session_a).unwrap().path(
            "trickplay",
            &[&item_id, "s1", "2", "0"],
            "jpg",
        );
        let _ = std::fs::remove_file(&path_a);

        assert_eq!(
            fetch_cached_tile_bytes(&api, &session_a, gen_a, &item_id, "s1", 2, 0)
                .await
                .unwrap(),
            GRAYSCALE_4X4_JPEG
        );
        assert!(path_a.exists() && !path_a.to_string_lossy().contains("secret-alice-token"));
        fetch_cached_tile_bytes(&api, &session_a, gen_a, &item_id, "s1", 2, 0)
            .await
            .unwrap();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        let mut session_b = session_a;
        session_b.user_id = Some("bob".into());
        api.set_session(session_b.clone());
        let path_b = CacheScope::from_session(&session_b).unwrap().path(
            "trickplay",
            &[&item_id, "s1", "2", "0"],
            "jpg",
        );
        let _ = std::fs::remove_file(&path_b);
        fetch_cached_tile_bytes(&api, &session_b, api.generation(), &item_id, "s1", 2, 0)
            .await
            .unwrap();
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        server.abort();
        let _ = std::fs::remove_file(path_a);
        let _ = std::fs::remove_file(path_b);
    }
}
