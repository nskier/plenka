use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use tokio::sync::mpsc;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::api::{models::TrickplayInfo, Api, Session};
use crate::ui::cache::{self, CacheScope};

use super::ipc;

pub const TRICKPLAY_WINDOW_BYTES: usize = 50 * 1024 * 1024;
pub const TRICKPLAY_MAX_WINDOW_TILES: i64 = 3;
pub const TRICKPLAY_TILE_CACHE_SIZE: usize = 16;
pub const TRICKPLAY_TILE_CACHE_BYTES: usize = 8 * 1024 * 1024;
const TRICKPLAY_FETCH_CONCURRENCY: usize = 4;

#[derive(Clone, Debug)]
pub enum TrickplayWindowData {
    Owned(Arc<Vec<u8>>),
    #[cfg(target_os = "linux")]
    Memfd {
        slot: usize,
        epoch: u64,
        len: usize,
    },
}

#[derive(Clone, Debug)]
pub struct TrickplayWindow {
    pub data: TrickplayWindowData,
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
    entries: VecDeque<(TrickplayTileKey, Bytes)>,
}

impl TrickplayTileCache {
    pub fn get(&mut self, key: &TrickplayTileKey) -> Option<Bytes> {
        let position = self.entries.iter().position(|(cached, _)| cached == key)?;
        let entry = self.entries.remove(position)?;
        let data = entry.1.clone();
        self.entries.push_back(entry);
        Some(data)
    }

    pub fn insert(&mut self, key: TrickplayTileKey, data: Bytes) {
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
    use std::ops::Range;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::ptr::NonNull;
    use std::sync::Arc;

    use anyhow::{anyhow, Context, Result};
    use tokio::sync::{mpsc, RwLock};

    use super::{ipc, TrickplayWindow, TrickplayWindowData};

    pub(crate) struct MemfdSlot {
        file: std::fs::File,
        ptr: Option<NonNull<u8>>,
        mapped_len: usize,
        valid_len: usize,
    }

    // SAFETY: `MemfdSlot` uniquely owns its `MAP_SHARED` mapping and is only
    // accessed behind its `RwLock` (shared reads or exclusive writes).
    unsafe impl Send for MemfdSlot {}
    unsafe impl Sync for MemfdSlot {}

    impl Drop for MemfdSlot {
        fn drop(&mut self) {
            self.unmap();
        }
    }

    impl MemfdSlot {
        fn new(file: std::fs::File) -> Self {
            Self {
                file,
                ptr: None,
                mapped_len: 0,
                valid_len: 0,
            }
        }

        fn unmap(&mut self) {
            if let Some(ptr) = self.ptr.take() {
                unsafe {
                    let _ = libc::munmap(ptr.as_ptr().cast::<libc::c_void>(), self.mapped_len);
                }
            }
            self.mapped_len = 0;
        }

        pub(crate) fn ensure_mut_slice(&mut self, needed: usize) -> std::io::Result<&mut [u8]> {
            if needed == 0 {
                self.valid_len = 0;
                return Ok(&mut []);
            }
            if needed > self.mapped_len {
                self.unmap();
                self.file.set_len(needed as u64)?;
                let raw = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        needed,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        self.file.as_raw_fd(),
                        0,
                    )
                };
                if raw == libc::MAP_FAILED {
                    return Err(std::io::Error::last_os_error());
                }
                self.ptr = Some(
                    NonNull::new(raw.cast::<u8>())
                        .ok_or_else(|| std::io::Error::other("mmap returned null"))?,
                );
                self.mapped_len = needed;
            }
            self.valid_len = needed;
            let ptr = self.ptr.expect("mapped above");
            // SAFETY: `needed <= self.mapped_len` and `&mut self` grants exclusive access.
            Ok(unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), needed) })
        }

        pub(crate) fn release(&mut self) {
            // Unmap before truncating so no mapping ever spans truncated pages.
            self.unmap();
            self.valid_len = 0;
            let _ = self.file.set_len(0);
        }

        pub(crate) fn read_range(&self, range: Range<usize>) -> Option<&[u8]> {
            let ptr = self.ptr?;
            // SAFETY: `self.valid_len <= self.mapped_len` is maintained by `ensure_mut_slice`.
            unsafe { std::slice::from_raw_parts(ptr.as_ptr(), self.valid_len) }.get(range)
        }
    }

    #[derive(Clone)]
    pub struct DirectMemfdTarget {
        pub(crate) write_target: Option<(usize, u64, Arc<RwLock<MemfdSlot>>)>,
        pub(crate) previous_slot: Option<(usize, Arc<RwLock<MemfdSlot>>)>,
    }

    pub struct TrickplayBuffers {
        pub(crate) slots: [Arc<RwLock<MemfdSlot>>; 2],
        pub(crate) raw_fds: [RawFd; 2],
        pub(crate) active: Option<usize>,
        pub(crate) awaiting_ack_fd: Option<i32>,
        pub(crate) epoch: u64,
        pub(crate) queued: Option<TrickplayWindow>,
    }

    impl TrickplayBuffers {
        pub fn raw_fds(&self) -> [RawFd; 2] {
            self.raw_fds
        }

        /// Snapshot direct-to-`memfd` handles. Direct writes into the inactive
        /// `memfd` are permitted ONLY when no previous window awaits ack.
        pub fn prepare_target(&self) -> DirectMemfdTarget {
            let write_target = self.awaiting_ack_fd.is_none().then(|| {
                let index = self.active.map_or(0, |active| 1 - active);
                (index, self.epoch, Arc::clone(&self.slots[index]))
            });
            let previous_slot = self
                .active
                .map(|active| (active, Arc::clone(&self.slots[active])));
            DirectMemfdTarget {
                write_target,
                previous_slot,
            }
        }

        pub fn clear_queued(&mut self) {
            self.queued = None;
            self.epoch = self.epoch.wrapping_add(1);
            if self.awaiting_ack_fd.is_none() {
                match self.active {
                    Some(active) => {
                        if let Ok(mut guard) = self.slots[1 - active].try_write() {
                            guard.release();
                        }
                    }
                    None => {
                        for slot in &self.slots {
                            if let Ok(mut guard) = slot.try_write() {
                                guard.release();
                            }
                        }
                    }
                }
            }
        }

        #[cfg(test)]
        pub(crate) async fn slot_file_len(&self, index: usize) -> u64 {
            self.slots[index]
                .read()
                .await
                .file
                .metadata()
                .map(|m| m.len())
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub(crate) async fn slot_bytes(&self, index: usize, len: usize) -> Vec<u8> {
            self.slots[index]
                .read()
                .await
                .read_range(0..len)
                .unwrap_or_default()
                .to_vec()
        }

        /// Publish a trickplay window into the inactive `memfd`, or queue it if
        /// the previous window has not yet been acknowledged by Lua.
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
            let target_fd = self.raw_fds[index];

            match &window.data {
                TrickplayWindowData::Memfd { slot, epoch, .. } => {
                    if *slot != index || *epoch != self.epoch {
                        return Err(anyhow!("stale direct trickplay memfd target"));
                    }
                }
                TrickplayWindowData::Owned(data) => {
                    let mut guard = Arc::clone(&self.slots[index]).write_owned().await;
                    let data = Arc::clone(data);
                    tokio::task::spawn_blocking(move || {
                        guard.ensure_mut_slice(data.len())?.copy_from_slice(&data);
                        Ok::<(), std::io::Error>(())
                    })
                    .await
                    .context("joining trickplay buffer writer")?
                    .context("writing trickplay buffer")?;
                }
            }

            self.active = Some(index);
            self.awaiting_ack_fd = Some(target_fd);
            self.epoch = self.epoch.wrapping_add(1);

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

        /// Acknowledge `jellyfin-trickplay-ready` for `active_fd`, unlocking
        /// the inactive buffer for zero-page-fault reuse and returning any
        /// queued window waiting for publication.
        pub async fn acknowledge(&mut self, active_fd: i32) -> Option<TrickplayWindow> {
            let active = self.active?;
            if self.raw_fds[active] != active_fd {
                return None;
            }
            if self.awaiting_ack_fd == Some(active_fd) {
                self.awaiting_ack_fd = None;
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

        let file_a = create("jellyfin-trickplay-a")?;
        let file_b = create("jellyfin-trickplay-b")?;
        let raw_fds = [file_a.as_raw_fd(), file_b.as_raw_fd()];
        Ok(Some(TrickplayBuffers {
            slots: [
                Arc::new(RwLock::new(MemfdSlot::new(file_a))),
                Arc::new(RwLock::new(MemfdSlot::new(file_b))),
            ],
            raw_fds,
            active: None,
            awaiting_ack_fd: None,
            epoch: 0,
            queued: None,
        }))
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use anyhow::Result;
    use tokio::sync::mpsc;

    use super::{ipc, TrickplayWindow};

    #[derive(Clone, Default)]
    pub struct DirectMemfdTarget;

    pub struct TrickplayBuffers;

    impl TrickplayBuffers {
        pub fn prepare_target(&self) -> DirectMemfdTarget {
            DirectMemfdTarget
        }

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

pub use platform::{create_trickplay_buffers, DirectMemfdTarget, TrickplayBuffers};

pub async fn send_trickplay_clear(commands: &mpsc::Sender<ipc::MpvCommand>) {
    let _ = commands
        .send(ipc::MpvCommand::ScriptMessageTo {
            target: "thumbfast".into(),
            args: vec!["jellyfin-trickplay-clear".into()],
        })
        .await;
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

enum OverlapSource {
    Owned(Arc<Vec<u8>>),
    #[cfg(target_os = "linux")]
    Memfd(tokio::sync::OwnedRwLockReadGuard<platform::MemfdSlot>),
}

impl OverlapSource {
    fn slice(&self, range: Range<usize>) -> Option<&[u8]> {
        match self {
            Self::Owned(data) => data.get(range),
            #[cfg(target_os = "linux")]
            Self::Memfd(guard) => guard.read_range(range),
        }
    }
}

struct DecodedTile {
    tile_index: i64,
    pixels: Vec<u8>,
    is_bgra: bool,
    stride: usize,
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
) -> Result<Bytes> {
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
    memfd_target: Option<DirectMemfdTarget>,
) -> Result<TrickplayWindow> {
    let TrickplayGeometry {
        width,
        height,
        interval,
        total,
        frame_bytes,
        frames_per_tile,
        ..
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

    // Acquire active-slot read lock BEFORE inactive-slot write lock so lock
    // order is fixed.
    let mut overlap_copy = None;
    if let Some(prev) = previous.filter(|p| p.frame_bytes_matches(frame_bytes)) {
        let ov_start = first.max(prev.first);
        let ov_end = (first + count).min(prev.first + prev.count);
        if ov_start < ov_end {
            let src_start = (ov_start - prev.first) as usize * frame_bytes;
            let src_end = (ov_end - prev.first) as usize * frame_bytes;
            let source = match &prev.data {
                TrickplayWindowData::Owned(bytes) if src_end <= bytes.len() => {
                    Some(OverlapSource::Owned(Arc::clone(bytes)))
                }
                #[cfg(target_os = "linux")]
                TrickplayWindowData::Memfd { slot, len, .. } if src_end <= *len => {
                    match memfd_target.as_ref().and_then(|t| t.previous_slot.as_ref()) {
                        Some((prev_idx, prev_arc)) if prev_idx == slot => Some(
                            OverlapSource::Memfd(Arc::clone(prev_arc).read_owned().await),
                        ),
                        _ => None,
                    }
                }
                _ => None,
            };
            overlap_copy = source.map(|src| (ov_start, ov_end, src_start..src_end, src));
        }
    }

    let overlap_bounds = overlap_copy.as_ref().map(|(s, e, _, _)| (*s, *e));
    let mut needed_tiles: Vec<i64> = (first_tile..=last_tile)
        .filter(|&tile_index| {
            let s = (tile_index * frames_per_tile).max(first);
            let e = ((tile_index + 1) * frames_per_tile).min(first + count);
            s < e && overlap_bounds.is_none_or(|(ov_s, ov_e)| s < ov_s || e > ov_e)
        })
        .collect();
    let center_tile = (first_tile + last_tile) / 2;
    needed_tiles.sort_by_key(|&tile_index| ((tile_index - center_tile).abs(), tile_index));

    #[cfg(target_os = "linux")]
    let target_slot = match memfd_target.and_then(|t| t.write_target) {
        Some((slot, epoch, arc)) => Some((slot, epoch, arc.write_owned().await)),
        None => None,
    };
    #[cfg(not(target_os = "linux"))]
    let _ = memfd_target;

    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(Arc::clone(&cancel));

    // One blocking writer owns the target buffer exclusively (`MAP_SHARED` memfd
    // write guard or `Vec<u8>`), copies overlap immediately, and scatters each
    // decoded tile directly into the output as parallel decoders complete.
    let (tile_tx, mut tile_rx) = mpsc::channel::<DecodedTile>(TRICKPLAY_FETCH_CONCURRENCY);
    let writer_cancel = Arc::clone(&cancel);
    let writer_handle = tokio::task::spawn_blocking(move || -> Result<TrickplayWindowData> {
        #[cfg(target_os = "linux")]
        let mut memfd_guard = target_slot;
        let mut owned_buf = Vec::new();
        let out: &mut [u8] = {
            #[cfg(target_os = "linux")]
            if let Some((_, _, guard)) = memfd_guard.as_mut() {
                guard
                    .ensure_mut_slice(output_bytes)
                    .context("mapping trickplay memfd")?
            } else {
                owned_buf.resize(output_bytes, 0);
                &mut owned_buf
            }
            #[cfg(not(target_os = "linux"))]
            {
                owned_buf.resize(output_bytes, 0);
                &mut owned_buf
            }
        };

        if let Some((ov_start, ov_end, src_range, src)) = overlap_copy {
            let dst_start = (ov_start - first) as usize * frame_bytes;
            let dst_end = (ov_end - first) as usize * frame_bytes;
            let bytes = src
                .slice(src_range)
                .context("trickplay overlap source out of bounds")?;
            out[dst_start..dst_end].copy_from_slice(bytes);
        }

        while let Some(tile) = tile_rx.blocking_recv() {
            if writer_cancel.load(Ordering::Relaxed) {
                return Err(anyhow!("trickplay window build cancelled"));
            }
            copy_pixels_to_bgra(
                &tile.pixels,
                tile.is_bgra,
                tile.stride,
                geometry,
                tile.tile_index,
                first,
                count,
                overlap_bounds,
                out,
            )?;
        }

        #[cfg(target_os = "linux")]
        if let Some((slot, epoch, guard)) = memfd_guard {
            drop(guard);
            return Ok(TrickplayWindowData::Memfd {
                slot,
                epoch,
                len: output_bytes,
            });
        }
        Ok(TrickplayWindowData::Owned(Arc::new(owned_buf)))
    });

    // Bound concurrent fetch + decode + send to `TRICKPLAY_FETCH_CONCURRENCY`
    // so small tile grids cannot enqueue unbounded blocking workers or buffers.
    let item_id = &target.item_id;
    let media_source_id = &target.media_source_id;
    let mut pipeline = stream::iter(needed_tiles)
        .map(|tile_index| {
            let tile_cache = Arc::clone(tile_cache);
            let tx = tile_tx.clone();
            let cancel_flag = Arc::clone(&cancel);
            let key = TrickplayTileKey {
                item_id: item_id.clone(),
                media_source_id: media_source_id.clone(),
                width,
                tile_index,
            };
            async move {
                let cached = tile_cache.lock().await.get(&key);
                let tile = match cached {
                    Some(tile) => tile,
                    None => {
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
                        tile_cache.lock().await.insert(key, bytes.clone());
                        bytes
                    }
                };
                let decoded = tokio::task::spawn_blocking(move || {
                    decode_jpeg_mosaic(&tile, tile_index, geometry, Some(cancel_flag))
                })
                .await
                .context("joining trickplay decoder")??;
                tx.send(decoded)
                    .await
                    .map_err(|_| anyhow!("trickplay writer closed"))
            }
        })
        .buffer_unordered(TRICKPLAY_FETCH_CONCURRENCY);

    while let Some(res) = pipeline.next().await {
        res?;
    }
    drop(pipeline);
    drop(tile_tx);

    let data = writer_handle.await.context("joining trickplay writer")??;

    Ok(TrickplayWindow {
        data,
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

fn decode_jpeg_mosaic(
    tile: &[u8],
    tile_index: i64,
    geometry: TrickplayGeometry,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<DecodedTile> {
    let expected_w = usize::try_from(geometry.width)
        .ok()
        .and_then(|w| usize::try_from(geometry.tile_width).ok()?.checked_mul(w))
        .context("trickplay mosaic width overflow")?;
    let expected_h = usize::try_from(geometry.height)
        .ok()
        .and_then(|h| usize::try_from(geometry.tile_height).ok()?.checked_mul(h))
        .context("trickplay mosaic height overflow")?;

    let base_options = DecoderOptions::default()
        .set_max_width(expected_w.max(1))
        .set_max_height(expected_h.max(1));
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(tile), base_options);
    if let Some(flag) = cancel {
        decoder.set_cancel(move || flag.load(Ordering::Relaxed));
    }
    decoder
        .decode_headers()
        .context("decoding trickplay tile headers")?;
    let info = decoder
        .info()
        .context("decoded trickplay tile header is empty")?;
    if usize::from(info.width) != expected_w || usize::from(info.height) != expected_h {
        return Err(anyhow!("trickplay tile dimensions do not match manifest"));
    }

    // YCbCr decodes straight to BGRA via SIMD; Luma decodes to RGBA ([Y,Y,Y,255] == BGRA).
    let (out_cs, is_bgra) = match decoder.input_colorspace() {
        Some(ColorSpace::YCbCr) => (ColorSpace::BGRA, true),
        Some(ColorSpace::Luma) => (ColorSpace::RGBA, true),
        _ => (ColorSpace::RGB, false),
    };
    decoder.set_options(base_options.jpeg_set_out_colorspace(out_cs));
    let pixels = decoder.decode().context("decoding trickplay tile")?;
    let stride = expected_w
        .checked_mul(if is_bgra { 4 } else { 3 })
        .context("trickplay mosaic stride overflow")?;
    Ok(DecodedTile {
        tile_index,
        pixels,
        is_bgra,
        stride,
    })
}

#[allow(clippy::too_many_arguments)]
fn copy_pixels_to_bgra(
    pixels: &[u8],
    is_bgra: bool,
    stride: usize,
    geometry: TrickplayGeometry,
    tile_index: i64,
    first: i64,
    count: i64,
    overlap: Option<(i64, i64)>,
    output: &mut [u8],
) -> Result<()> {
    let frame_w = geometry.width as usize;
    let frame_h = geometry.height as usize;
    let row_src_len = frame_w
        .checked_mul(if is_bgra { 4 } else { 3 })
        .context("trickplay row source overflow")?;
    let row_dst_len = frame_w
        .checked_mul(4)
        .context("trickplay row target overflow")?;

    for tile_y in 0..geometry.tile_height {
        for tile_x in 0..geometry.tile_width {
            let absolute =
                tile_index * geometry.frames_per_tile + tile_y * geometry.tile_width + tile_x;
            if absolute < first
                || absolute >= first + count
                || overlap.is_some_and(|(s, e)| absolute >= s && absolute < e)
            {
                continue;
            }
            let frame_offset = (absolute - first) as usize * geometry.frame_bytes;
            let x_bytes = tile_x as usize * row_src_len;
            for row_index in 0..frame_h {
                let y = tile_y as usize * frame_h + row_index;
                let start = y
                    .checked_mul(stride)
                    .and_then(|row_off| row_off.checked_add(x_bytes))
                    .context("trickplay pixel offset overflow")?;
                let source = pixels
                    .get(start..start + row_src_len)
                    .context("trickplay decoded buffer truncated")?;
                let target_start = frame_offset + row_index * row_dst_len;
                let dst = output
                    .get_mut(target_start..target_start + row_dst_len)
                    .context("trickplay output buffer overflow")?;
                if is_bgra {
                    dst.copy_from_slice(source);
                } else {
                    for (target, pixel) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(source.as_chunks::<3>().0.iter())
                    {
                        *target = [pixel[2], pixel[1], pixel[0], 255];
                    }
                }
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
    pub memfd_target: Option<DirectMemfdTarget>,
    pub generation: u64,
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
            req.memfd_target,
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            data: TrickplayWindowData::Owned(Arc::new(vec![byte; 32])),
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
        for fd in buffers.raw_fds() {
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
    async fn double_buffer_ack_gating_queues_latest_and_releases_on_clear() {
        let mut buffers = create_trickplay_buffers().unwrap().unwrap();
        let (tx, mut rx) = mpsc::channel(8);

        assert!(buffers
            .publish_or_queue(&tx, sample_window(0, 10, 1))
            .await
            .unwrap());
        let fd0 = buffers.raw_fds()[0];
        match rx.recv().await.unwrap() {
            ipc::MpvCommand::ScriptMessageTo { args, .. } => {
                assert_eq!(args[0], "jellyfin-trickplay-window");
                assert_eq!(args[5], format!("@{fd0}"));
            }
            _ => panic!("expected window command"),
        }

        // Before ack, direct memfd writes are blocked and newer windows queue
        // without touching buffer 1.
        assert!(buffers.prepare_target().write_target.is_none());
        assert!(!buffers
            .publish_or_queue(&tx, sample_window(10, 10, 2))
            .await
            .unwrap());
        assert!(!buffers
            .publish_or_queue(&tx, sample_window(20, 10, 3))
            .await
            .unwrap());
        assert_eq!(buffers.slot_file_len(1).await, 0);
        assert!(rx.try_recv().is_err());

        // Wrong fd does not unlock; active fd returns latest queued (first=20).
        assert!(buffers.acknowledge(buffers.raw_fds()[1]).await.is_none());
        let queued = buffers.acknowledge(fd0).await.unwrap();
        assert_eq!(queued.first, 20);
        assert!(buffers.publish_or_queue(&tx, queued).await.unwrap());
        let fd1 = buffers.raw_fds()[1];
        match rx.recv().await.unwrap() {
            ipc::MpvCommand::ScriptMessageTo { args, .. } => {
                assert_eq!(args[5], format!("@{fd1}"));
                assert_eq!(args[6], "20");
            }
            _ => panic!("expected second window command"),
        }
        assert_eq!(buffers.slot_bytes(1, 4).await, vec![3, 3, 3, 3]);

        // Ack keeps mapped pages warm until episode clear releases inactive slot 0.
        assert!(buffers.acknowledge(fd1).await.is_none());
        assert_eq!(
            buffers.prepare_target().write_target.map(|(i, _, _)| i),
            Some(0)
        );
        buffers.clear_queued();
        assert_eq!(buffers.slot_file_len(0).await, 0);
        assert_eq!(buffers.slot_file_len(1).await, 32);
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
        let mut output = vec![0_u8; 4 * geometry.frame_bytes];

        let decoded = decode_jpeg_mosaic(GRAYSCALE_4X4_JPEG, 0, geometry, None).unwrap();
        copy_pixels_to_bgra(
            &decoded.pixels,
            decoded.is_bgra,
            decoded.stride,
            geometry,
            0,
            0,
            4,
            None,
            &mut output,
        )
        .unwrap();
        assert!(output.iter().any(|&b| b != 0));
        assert!(output.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        let rgb_mosaic = [10u8, 20, 30].repeat(16);
        let mut out_rgb = vec![0_u8; 4 * geometry.frame_bytes];
        copy_pixels_to_bgra(
            &rgb_mosaic,
            false,
            12,
            geometry,
            0,
            0,
            4,
            None,
            &mut out_rgb,
        )
        .unwrap();
        assert_eq!(&out_rgb[..4], &[30, 20, 10, 255]);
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
        cache.insert(key(1), Bytes::from(vec![0; 3 * 1024 * 1024]));
        cache.insert(key(2), Bytes::from(vec![0; 3 * 1024 * 1024]));
        cache.insert(key(3), Bytes::from(vec![0; 3 * 1024 * 1024]));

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
    #[allow(clippy::await_holding_lock)]
    async fn trickplay_tiles_persist_to_account_scoped_disk_cache_and_isolate_accounts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let _env_guard = crate::ui::cache::CACHE_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn direct_memfd_build_matches_owned_and_reuses_overlap_without_refetch() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let requests = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let counter = Arc::clone(&requests);
        tokio::spawn(async move {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                GRAYSCALE_4X4_JPEG.len()
            );
            while let Ok((mut s, _)) = listener.accept().await {
                let _ = s.read(&mut [0u8; 512]).await;
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(GRAYSCALE_4X4_JPEG).await;
            }
        });

        let (api, _) = Api::new(crate::api::Client::new(&base, "test".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user".into());
        session.token = Some("tok".into());
        api.set_session(session.clone());
        let gen = api.generation();
        let target = TrickplayTarget {
            item_id: "item-1".into(),
            media_source_id: "src-1".into(),
            info: TrickplayInfo {
                width: Some(2),
                height: Some(2),
                interval: Some(10_000),
                tile_width: Some(2),
                tile_height: Some(2),
                tile_count: Some(3),
                thumbnail_count: Some(12),
                bandwidth: None,
            },
        };

        let cache = Arc::new(tokio::sync::Mutex::new(TrickplayTileCache::default()));
        let mut buffers = create_trickplay_buffers().unwrap().unwrap();
        let (tx, mut rx) = mpsc::channel(4);

        let geom = trickplay_geometry(&target.info).unwrap();
        let plan = window_plan(geom, 0.0, true);
        let w1 = build_trickplay_window_for_plan(
            &api,
            &session,
            gen,
            &target,
            geom,
            plan,
            None,
            &cache,
            Some(buffers.prepare_target()),
        )
        .await
        .unwrap();
        assert!(matches!(
            w1.data,
            TrickplayWindowData::Memfd { slot: 0, .. }
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 3);

        assert!(buffers.publish_or_queue(&tx, w1.clone()).await.unwrap());
        let _ = rx.recv().await.unwrap();
        assert!(buffers.acknowledge(buffers.raw_fds()[0]).await.is_none());

        let owned = build_trickplay_window_for_plan(
            &api, &session, gen, &target, geom, plan, None, &cache, None,
        )
        .await
        .unwrap();
        let TrickplayWindowData::Owned(expected) = owned.data else {
            panic!("expected owned data");
        };
        assert_eq!(buffers.slot_bytes(0, expected.len()).await, *expected);

        let w2 = build_trickplay_window_for_plan(
            &api,
            &session,
            gen,
            &target,
            geom,
            plan,
            Some(&w1),
            &cache,
            Some(buffers.prepare_target()),
        )
        .await
        .unwrap();
        assert!(matches!(
            w2.data,
            TrickplayWindowData::Memfd { slot: 1, .. }
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        assert_eq!(buffers.slot_bytes(1, expected.len()).await, *expected);
    }
}
