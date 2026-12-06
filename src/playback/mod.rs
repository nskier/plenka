pub mod ipc;

use std::ffi::CString;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures::{stream, StreamExt};
use gdk_pixbuf::prelude::*;
use serde_json::json;
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::api::{models::*, Api};

pub const PLAY_DIRECT: &str = "DirectPlay";
pub const PLAY_DIRECT_STREAM: &str = "DirectStream";
pub const PLAY_TRANSCODE: &str = "Transcode";
const TRICKPLAY_WINDOW_BYTES: usize = 50 * 1024 * 1024;
const TRICKPLAY_MICROBATCHES: i64 = 10;
const TRICKPLAY_TILE_CACHE_SIZE: usize = 4;
const TRICKPLAY_TILE_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ExternalSubtitle {
    pub url: String,
    pub title: String,
    pub selected: bool,
}

/// Result of stream negotiation for an item.
#[derive(Clone, Debug)]
pub struct StreamDecision {
    pub url: String,
    pub media_source: MediaSourceInfo,
    pub play_method: String,
    pub play_session_id: Option<String>,
    pub resumable_ticks: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct PlayOptions {
    pub item_id: String,
    pub item_name: String,
    pub media_source_id: String,
    pub title: String,
    pub aid: Option<i64>,
    pub sid: Option<i64>,
    pub subtitle_off: bool,
    pub external_subtitles: Vec<ExternalSubtitle>,
    pub resume_ticks: Option<i64>,
    pub run_time_ticks: Option<i64>,
    pub is_tv: bool,
    pub series_name: Option<String>,
    pub season_name: Option<String>,
    pub container: Option<String>,
    pub play_method: String,
    pub play_session_id: Option<String>,
    pub device_id: String,
    pub trickplay: Option<TrickplayInfo>,
}

#[derive(Clone, Debug)]
pub struct PlaylistEntry {
    pub decision: StreamDecision,
    pub options: PlayOptions,
}

#[derive(Clone)]
struct TrickplayWindow {
    data: Arc<Vec<u8>>,
    first: i64,
    count: i64,
    total: i64,
    interval: i64,
    width: i64,
    height: i64,
    microbatch_frames: i64,
    focus_microbatch: i64,
}

struct TrickplayBuffers {
    files: [std::fs::File; 2],
    active: Option<usize>,
}

#[derive(Default)]
struct TrickplayTileCache {
    entries: std::collections::VecDeque<(i64, Arc<Vec<u8>>)>,
}

impl TrickplayTileCache {
    fn get(&mut self, index: i64) -> Option<Arc<Vec<u8>>> {
        let position = self
            .entries
            .iter()
            .position(|(cached, _)| *cached == index)?;
        let entry = self.entries.remove(position)?;
        let data = entry.1.clone();
        self.entries.push_back(entry);
        Some(data)
    }

    fn insert(&mut self, index: i64, data: Arc<Vec<u8>>) {
        if data.len() > TRICKPLAY_TILE_CACHE_BYTES {
            return;
        }
        while self.entries.len() >= TRICKPLAY_TILE_CACHE_SIZE
            || self
                .entries
                .iter()
                .map(|(_, data)| data.len())
                .sum::<usize>()
                + data.len()
                > TRICKPLAY_TILE_CACHE_BYTES
        {
            if self.entries.pop_front().is_none() {
                break;
            }
        }
        self.entries.push_back((index, data));
    }
}

#[derive(Clone, Copy)]
struct TrickplayGeometry {
    width: i64,
    height: i64,
    tile_width: i64,
    tile_height: i64,
    interval: i64,
    total: i64,
    frame_bytes: usize,
    frames_per_tile: i64,
}

#[derive(Clone, Copy)]
struct TrickplayWindowPlan {
    first: i64,
    count: i64,
    first_tile: i64,
    last_tile: i64,
    microbatch_frames: i64,
    focus_microbatch: i64,
}

fn trickplay_geometry(info: &TrickplayInfo) -> Result<TrickplayGeometry> {
    let width = info.width.context("trickplay width is missing")?;
    let height = info.height.context("trickplay height is missing")?;
    let tile_width = info.tile_width.context("trickplay tile width is missing")?;
    let tile_height = info
        .tile_height
        .context("trickplay tile height is missing")?;
    let interval = info.interval.context("trickplay interval is missing")?;
    let total = info
        .thumbnail_count
        .or_else(|| {
            info.tile_count
                .map(|count| count * tile_width * tile_height)
        })
        .context("trickplay thumbnail count is missing")?;
    if width <= 0 || height <= 0 || tile_width <= 0 || tile_height <= 0 || total <= 0 {
        return Err(anyhow!("invalid trickplay dimensions"));
    }
    let frame_bytes = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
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
        frames_per_tile: tile_width * tile_height,
    })
}

fn trickplay_window_plan(geometry: TrickplayGeometry, seconds: f64) -> TrickplayWindowPlan {
    let center = ((seconds.max(0.0) * 1000.0) as i64 / geometry.interval).min(geometry.total - 1);
    let microbatch_frames = ((TRICKPLAY_WINDOW_BYTES / TRICKPLAY_MICROBATCHES as usize)
        / geometry.frame_bytes)
        .max(1) as i64;
    let window_frames = (microbatch_frames * TRICKPLAY_MICROBATCHES).min(geometry.total);
    let total_microbatches = (geometry.total + microbatch_frames - 1) / microbatch_frames;
    let window_microbatches = (window_frames + microbatch_frames - 1) / microbatch_frames;
    let focus_microbatch = center / microbatch_frames;
    let first_microbatch = (focus_microbatch - TRICKPLAY_MICROBATCHES / 2)
        .max(0)
        .min(total_microbatches - window_microbatches);
    let first = first_microbatch * microbatch_frames;
    let count = window_frames.min(geometry.total - first);

    TrickplayWindowPlan {
        first,
        count,
        first_tile: first / geometry.frames_per_tile,
        last_tile: (first + count - 1) / geometry.frames_per_tile,
        microbatch_frames,
        focus_microbatch,
    }
}

/// Pick the highest-quality media source, preferring direct-play capability.
fn best_media_source(sources: &[MediaSourceInfo]) -> Option<&MediaSourceInfo> {
    sources
        .iter()
        .filter(|s| s.supports_direct_play == Some(true) || s.supports_direct_stream == Some(true))
        .max_by_key(|s| {
            let bitrate = s.bitrate.unwrap_or(0) as i128;
            let prio: i128 = if s.supports_direct_play == Some(true) {
                50_000
            } else {
                40_000
            };
            (prio + bitrate / 1000) as i128
        })
        .or_else(|| sources.first())
}

/// Negotiate the best playback URL for an item (direct stream, or transcode).
pub async fn negotiate(
    api: &Api,
    item: &BaseItemDto,
    audio_stream_index: Option<i64>,
    subtitle_stream_index: Option<i64>,
    subtitle_off: bool,
) -> Result<StreamDecision> {
    let item_id = item.id.as_deref().context("item has no id")?;

    let preferred_source = item
        .media_sources
        .as_deref()
        .and_then(best_media_source)
        .and_then(|source| source.id.as_deref());
    let info = api
        .playback_info(
            item_id,
            preferred_source,
            audio_stream_index,
            subtitle_stream_index,
            subtitle_off,
        )
        .await?;
    let play_session_id = info.play_session_id;
    let resumable_ticks = info
        .user_data
        .and_then(|user_data| user_data.playback_position_ticks);
    let sources = info.media_sources.unwrap_or_default();
    let src = best_media_source(&sources).context("no playable media source")?;

    let can_direct =
        src.supports_direct_play == Some(true) || src.supports_direct_stream == Some(true);
    let is_direct_play = src.supports_direct_play == Some(true);
    let method = if is_direct_play {
        PLAY_DIRECT
    } else {
        PLAY_DIRECT_STREAM
    };
    let mut decision = stream_decision(api, item, src, method, is_direct_play);
    if !can_direct {
        let transcode_url = src
            .transcoding_url
            .clone()
            .context("server offered no transcode URL")?;
        decision.url = api.sanitize_server_url(&transcode_url)?;
        decision.play_method = PLAY_TRANSCODE.to_string();
    }
    decision.play_session_id = play_session_id;
    decision.resumable_ticks = resumable_ticks;
    Ok(decision)
}

fn stream_decision(
    api: &Api,
    item: &BaseItemDto,
    src: &MediaSourceInfo,
    play_method: &str,
    static_stream: bool,
) -> StreamDecision {
    let item_id = item.id.as_deref().unwrap_or_default();
    let src_id = src.id.as_deref().unwrap_or_default();
    let mut query = vec![format!("MediaSourceId={src_id}")];
    if let Some(live) = &src.live_stream_id {
        query.push(format!("LiveStreamId={live}"));
    }
    let url = api.build_url(&format!(
        "/Videos/{item_id}/stream?static={static_stream}&{}",
        query.join("&")
    ));
    StreamDecision {
        url,
        media_source: src.clone(),
        play_method: play_method.to_string(),
        play_session_id: None,
        resumable_ticks: None,
    }
}

/// Spawn mpv for the given stream and start watching it for playback
/// reporting. Returns when the playback task is kicked off.
pub async fn play(api: &Api, decision: StreamDecision, opts: PlayOptions) -> Result<()> {
    play_playlist(
        api,
        vec![PlaylistEntry {
            decision,
            options: opts,
        }],
        0,
    )
    .await
}

pub async fn play_playlist(
    api: &Api,
    entries: Vec<PlaylistEntry>,
    start_index: usize,
) -> Result<()> {
    let start = entries
        .get(start_index)
        .context("playlist start entry is missing")?;
    let base = api.snapshot();
    let auth_header = base.auth_header_value();
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let socket_path = runtime_dir.join(format!(
        "jellyfin-mpv-{}-{}-{unique}.sock",
        std::process::id(),
        base.device_id
    ));
    let _ = std::fs::remove_file(&socket_path);
    let socket_path = socket_path.to_string_lossy().into_owned();
    let mut playlist_files = Vec::new();
    if start_index > 0 {
        let path = runtime_dir.join(format!("jellyfin-mpv-{unique}-before.m3u8"));
        std::fs::write(&path, playlist_contents(&entries, 0, start_index))
            .context("writing earlier season episodes")?;
        playlist_files.push((path, true));
    }
    if start_index + 1 < entries.len() {
        let path = runtime_dir.join(format!("jellyfin-mpv-{unique}-after.m3u8"));
        std::fs::write(
            &path,
            playlist_contents(&entries, start_index + 1, entries.len()),
        )
        .context("writing later season episodes")?;
        playlist_files.push((path, false));
    }

    let trickplay_dir = if entries
        .iter()
        .any(|entry| entry.options.trickplay.is_some())
    {
        let dir = runtime_dir.join(format!("jellyfin-mpv-trickplay-{unique}"));
        std::fs::create_dir(&dir).context("creating trickplay directory")?;
        if let Err(error) =
            std::fs::write(dir.join("thumbfast.lua"), include_bytes!("thumbfast.lua"))
        {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(error).context("writing trickplay adapter");
        }
        Some(dir)
    } else {
        None
    };
    let trickplay_buffers = entries
        .iter()
        .any(|entry| entry.options.trickplay.is_some())
        .then(create_trickplay_buffers)
        .transpose()?;

    let mut cmd = Command::new("mpv");
    cmd.args(mpv_arguments(
        &start.decision.url,
        &socket_path,
        &auth_header,
        &start.options,
        trickplay_dir.as_deref(),
        entries.len() == 1,
    ))
    .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            for (path, _) in &playlist_files {
                let _ = std::fs::remove_file(path);
            }
            if let Some(dir) = &trickplay_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(error).context("failed to start mpv — is it installed?");
        }
    };

    // Wait for the IPC socket to appear, then connect.
    let Some(stream) = wait_for_socket(&socket_path).await else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        let _ = std::fs::remove_file(&socket_path);
        for (path, _) in &playlist_files {
            let _ = std::fs::remove_file(path);
        }
        if let Some(dir) = &trickplay_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        return Err(anyhow!("mpv did not open its IPC socket"));
    };

    let (tx, mut rx) = mpsc::channel(64);
    let (ipc_commands, ipc_command_rx) = mpsc::channel(8);
    let use_ipc_resume = entries.len() > 1;
    let ipc_playlist = entries
        .iter()
        .map(|entry| {
            let external_subtitles = (entry.decision.play_method != PLAY_TRANSCODE)
                .then(|| entry.options.external_subtitles.clone())
                .unwrap_or_default();
            let selected_external = external_subtitles.iter().any(|subtitle| subtitle.selected);
            let subtitle = (entry.decision.play_method != PLAY_TRANSCODE && !selected_external)
                .then(|| subtitle_selection(&entry.decision.media_source, entry.options.sid))
                .flatten();
            ipc::PlaylistConfig {
                url: entry.decision.url.clone(),
                title: entry.options.title.clone(),
                subtitle,
                external_subtitles,
                subtitle_off: entry.options.subtitle_off,
                resume_seconds: use_ipc_resume
                    .then(|| {
                        entry
                            .options
                            .resume_ticks
                            .map(|ticks| ticks as f64 / 10_000_000.0)
                    })
                    .flatten(),
            }
        })
        .collect();
    tokio::spawn(ipc::playlist_reader(
        stream,
        tx.clone(),
        ipc_playlist,
        playlist_files
            .iter()
            .map(|(path, before)| (path.to_string_lossy().into_owned(), *before))
            .collect(),
        start_index,
        ipc_command_rx,
    ));

    // Do not report playback until mpv confirms that the media loaded. This
    // prevents a failed URL from being recorded as an active session.
    let startup = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match rx.recv().await {
                Some(ipc::MpvEvent::Loaded(index)) => break Ok(index),
                Some(ipc::MpvEvent::Error(reason)) => {
                    break Err(anyhow!("mpv failed to load media: {reason}"));
                }
                Some(ipc::MpvEvent::Closed) | None => {
                    break Err(anyhow!("mpv closed before media loaded"));
                }
                Some(_) => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err(anyhow!("timed out waiting for mpv to load media")));
    let active_index = match startup {
        Ok(index) => index,
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = std::fs::remove_file(&socket_path);
            for (path, _) in &playlist_files {
                let _ = std::fs::remove_file(path);
            }
            if let Some(dir) = &trickplay_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(error);
        }
    };

    // Start consuming IPC before the network report so mpv remains responsive
    // if the Jellyfin server is slow to acknowledge playback.
    let active = &entries[active_index];
    let start_payload = session_payload(
        &active.options,
        active.decision.media_source.id.as_deref(),
        active.options.resume_ticks.unwrap_or(0),
        false,
        true,
    );
    let _ = api.report_playing(start_payload).await;

    tokio::spawn(report_loop(
        api.clone(),
        api.generation(),
        entries,
        active_index,
        socket_path,
        rx,
        child,
        playlist_files,
        trickplay_dir,
        trickplay_buffers,
        ipc_commands,
    ));
    Ok(())
}

fn playlist_contents(entries: &[PlaylistEntry], start: usize, end: usize) -> String {
    let mut playlist = String::from("#EXTM3U\n");
    for entry in &entries[start..end] {
        let title = entry.options.title.replace(['\r', '\n'], " ");
        playlist.push_str(&format!("#EXTINF:-1,{title}\n{}\n", entry.decision.url));
    }
    playlist
}

fn mpv_arguments(
    url: &str,
    socket_path: &str,
    auth_header: &str,
    opts: &PlayOptions,
    trickplay_dir: Option<&Path>,
    include_start: bool,
) -> Vec<String> {
    let mut args = vec![
        url.to_string(),
        format!("--force-media-title={}", opts.title),
        format!("--input-ipc-server={socket_path}"),
        format!(
            "--http-header-fields=Authorization: {}",
            auth_header.replace(',', "\\,")
        ),
    ];
    if let Some(dir) = trickplay_dir {
        args.push(format!("--script={}", dir.join("thumbfast.lua").display()));
    }
    if let Some(aid) = opts.aid {
        args.push(format!("--aid={aid}"));
    }
    if opts.subtitle_off {
        args.push("--sid=no".to_string());
    }
    if include_start {
        if let Some(ticks) = opts.resume_ticks {
            let secs = ticks as f64 / 10_000_000.0;
            args.push(format!("--start={secs}"));
        }
    }
    args
}

fn subtitle_selection(
    source: &MediaSourceInfo,
    selected_stream_index: Option<i64>,
) -> Option<ipc::SubtitleSelection> {
    let stream_index = selected_stream_index?;
    let position = source
        .media_streams
        .as_deref()?
        .iter()
        .filter(|stream| {
            stream.stream_type == "Subtitle"
                && stream.delivery_method.as_deref() != Some("External")
                && stream.is_external != Some(true)
        })
        .position(|stream| stream.index == Some(stream_index))?;
    Some(ipc::SubtitleSelection {
        stream_index,
        position,
    })
}

fn create_trickplay_buffers() -> Result<TrickplayBuffers> {
    fn create(name: &str) -> Result<std::fs::File> {
        let name = CString::new(name)?;
        let fd = unsafe { libc::memfd_create(name.as_ptr(), 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .context("creating trickplay memory buffer");
        }
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    Ok(TrickplayBuffers {
        files: [
            create("jellyfin-trickplay-a")?,
            create("jellyfin-trickplay-b")?,
        ],
        active: None,
    })
}

async fn build_trickplay_window(
    api: &Api,
    item_id: &str,
    media_source_id: &str,
    info: &TrickplayInfo,
    seconds: f64,
    previous: Option<&TrickplayWindow>,
    tile_cache: &Arc<tokio::sync::Mutex<TrickplayTileCache>>,
) -> Result<TrickplayWindow> {
    let geometry = trickplay_geometry(info)?;
    let plan = trickplay_window_plan(geometry, seconds);
    let TrickplayGeometry {
        width,
        height,
        tile_width,
        tile_height,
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
        microbatch_frames,
        focus_microbatch,
    } = plan;
    let mut output = vec![0_u8; count as usize * frame_bytes];
    let overlap = previous.and_then(|previous| {
        let start = first.max(previous.first);
        let end = (first + count).min(previous.first + previous.count);
        (start < end).then_some((start, end, previous))
    });
    if let Some((start, end, previous)) = overlap {
        let source_start = (start - previous.first) as usize * frame_bytes;
        let source_end = (end - previous.first) as usize * frame_bytes;
        let target_start = (start - first) as usize * frame_bytes;
        output[target_start..target_start + source_end - source_start]
            .copy_from_slice(&previous.data[source_start..source_end]);
    }
    let mut row_data = vec![0_u8; width as usize * 4];
    let needed_tiles = (first_tile..=last_tile).filter(|tile_index| {
        let tile_start = tile_index * frames_per_tile;
        let tile_end = tile_start + frames_per_tile;
        overlap.is_none_or(|(start, end, _)| tile_start < start || tile_end > end)
    });
    let mut tiles = stream::iter(needed_tiles)
        .map(|tile_index| {
            let tile_cache = tile_cache.clone();
            async move {
                if let Some(tile) = tile_cache.lock().await.get(tile_index) {
                    return Ok((tile_index, tile));
                }
                let tile = Arc::new(api.get_bytes(&format!(
                "/Videos/{item_id}/Trickplay/{width}/{tile_index}.jpg?MediaSourceId={media_source_id}"
            ))
                .await?);
                tile_cache.lock().await.insert(tile_index, tile.clone());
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
                width,
                height,
                tile_width,
                tile_height,
                first,
                count,
                frame_bytes,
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
        microbatch_frames,
        focus_microbatch,
    })
}

#[allow(clippy::too_many_arguments)]
fn decode_trickplay_tile(
    tile: &[u8],
    tile_index: i64,
    width: i64,
    height: i64,
    tile_width: i64,
    tile_height: i64,
    first: i64,
    count: i64,
    frame_bytes: usize,
    overlap: Option<(i64, i64)>,
    row_data: &mut [u8],
    output: &mut [u8],
) -> Result<()> {
    let loader = gdk_pixbuf::PixbufLoader::new();
    loader.write(tile).context("decoding trickplay tile")?;
    loader.close().context("finishing trickplay tile decode")?;
    let pixbuf = loader.pixbuf().context("decoded trickplay tile is empty")?;
    if pixbuf.width() != width as i32 * tile_width as i32
        || pixbuf.height() != height as i32 * tile_height as i32
    {
        return Err(anyhow!("trickplay tile dimensions do not match manifest"));
    }
    let pixels = pixbuf.read_pixel_bytes();
    let pixels = pixels.as_ref();
    let channels = pixbuf.n_channels() as usize;
    let stride = pixbuf.rowstride() as usize;
    let frames_per_tile = tile_width * tile_height;

    for tile_y in 0..tile_height {
        for tile_x in 0..tile_width {
            let absolute = tile_index * frames_per_tile + tile_y * tile_width + tile_x;
            if absolute < first || absolute >= first + count {
                continue;
            }
            if overlap.is_some_and(|(start, end)| absolute >= start && absolute < end) {
                continue;
            }
            let frame_offset = (absolute - first) as usize * frame_bytes;
            for row_index in 0..height as usize {
                let start = (tile_y as usize * height as usize + row_index) * stride
                    + tile_x as usize * width as usize * channels;
                let source = &pixels[start..start + width as usize * channels];
                for (target, pixel) in row_data
                    .chunks_exact_mut(4)
                    .zip(source.chunks_exact(channels))
                {
                    target.copy_from_slice(&[
                        pixel[2],
                        pixel[1],
                        pixel[0],
                        pixel.get(3).copied().unwrap_or(255),
                    ]);
                }
                let target = frame_offset + row_index * width as usize * 4;
                output[target..target + row_data.len()].copy_from_slice(row_data);
            }
        }
    }
    Ok(())
}

async fn publish_trickplay_window(
    commands: &mpsc::Sender<ipc::MpvCommand>,
    buffers: &mut TrickplayBuffers,
    window: &TrickplayWindow,
) -> Result<()> {
    let index = buffers.active.map_or(0, |active| 1 - active);
    let file = &mut buffers.files[index];
    file.set_len(window.data.len() as u64)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&window.data)?;
    let source = format!("@{}", file.as_raw_fd());
    buffers.active = Some(index);
    let command = ipc::MpvCommand::ScriptMessageTo {
        target: "thumbfast".into(),
        args: vec![
            "jellyfin-trickplay-window".to_string(),
            window.count.to_string(),
            window.interval.to_string(),
            window.width.to_string(),
            window.height.to_string(),
            source,
            window.first.to_string(),
            window.total.to_string(),
            window.microbatch_frames.to_string(),
            window.focus_microbatch.to_string(),
        ],
    };
    commands
        .send(command)
        .await
        .map_err(|_| anyhow!("mpv IPC command channel closed"))?;
    Ok(())
}

fn release_old_trickplay_buffer(buffers: &mut TrickplayBuffers, active_fd: i32) {
    let Some(active) = buffers.active else {
        return;
    };
    if buffers.files[active].as_raw_fd() != active_fd {
        return;
    }
    let _ = buffers.files[1 - active].set_len(0);
}

fn fetch_trickplay_window(
    api: Api,
    item_id: String,
    media_source_id: String,
    info: TrickplayInfo,
    seconds: f64,
    previous: Option<TrickplayWindow>,
    tile_cache: Arc<tokio::sync::Mutex<TrickplayTileCache>>,
    generation: u64,
    debounce: bool,
    tx: mpsc::Sender<(u64, Result<TrickplayWindow>)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if debounce {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let result = build_trickplay_window(
            &api,
            &item_id,
            &media_source_id,
            &info,
            seconds,
            previous.as_ref(),
            &tile_cache,
        )
        .await;
        let _ = tx.send((generation, result)).await;
    })
}

#[cfg(test)]
fn window_covers(window: &TrickplayWindow, seconds: f64) -> bool {
    let frame = ((seconds.max(0.0) * 1000.0) as i64 / window.interval.max(1)).min(window.total - 1);
    frame >= window.first && frame < window.first + window.count
}

/// Poll until the mpv socket exists and we can connect to it.
async fn wait_for_socket(path: &str) -> Option<UnixStream> {
    for _ in 0..100 {
        if let Ok(stream) = UnixStream::connect(path).await {
            return Some(stream);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// Build a session payload for /Sessions/Playing.
pub fn session_payload(
    opts: &PlayOptions,
    media_source_id: Option<&str>,
    position_ticks: i64,
    is_paused: bool,
    is_start: bool,
) -> serde_json::Value {
    let mut body = json!({
        "ItemId": opts.item_id,
        "MediaSourceId": media_source_id.unwrap_or_default(),
        "CanSeek": true,
        "IsPaused": is_paused,
        "IsMuted": false,
        "VolumeLevel": 100,
        "PlayMethod": opts.play_method,
        "RepeatMode": "RepeatNone",
        "PositionTicks": position_ticks,
        "PlaySessionId": opts.play_session_id.as_deref().unwrap_or_default(),
    });
    if let Some(aid) = opts.aid {
        body["AudioStreamIndex"] = json!(aid);
    }
    if let Some(sid) = opts.sid {
        body["SubtitleStreamIndex"] = json!(sid);
    }
    if is_start {
        body["PlayType"] = json!("VideoCast");
    }
    body
}

async fn report_loop(
    api: Api,
    generation: u64,
    entries: Vec<PlaylistEntry>,
    initial_index: usize,
    socket_path: String,
    mut rx: mpsc::Receiver<ipc::MpvEvent>,
    mut child: tokio::process::Child,
    playlist_files: Vec<(PathBuf, bool)>,
    trickplay_dir: Option<PathBuf>,
    mut trickplay_buffers: Option<TrickplayBuffers>,
    ipc_commands: mpsc::Sender<ipc::MpvCommand>,
) {
    let mut active = true;
    let mut opts = entries[initial_index].options.clone();
    let mut media_source_id = entries[initial_index].decision.media_source.id.clone();
    let mut position = opts.resume_ticks.unwrap_or(0) as f64 / 10_000_000.0;
    let mut paused = false;
    let report_every = Duration::from_secs(10);
    let mut next_report = tokio::time::Instant::now() + report_every;
    let (trickplay_tx, mut trickplay_rx) = mpsc::channel(1);
    let mut trickplay_loading = false;
    let mut trickplay_task = None;
    let mut current_trickplay = None;
    let mut trickplay_generation = 0_u64;
    let mut trickplay_tile_cache = Arc::new(tokio::sync::Mutex::new(TrickplayTileCache::default()));
    if let Some(info) = opts
        .trickplay
        .clone()
        .filter(|_| trickplay_buffers.is_some())
    {
        trickplay_generation += 1;
        trickplay_loading = true;
        trickplay_task = Some(fetch_trickplay_window(
            api.clone(),
            opts.item_id.clone(),
            opts.media_source_id.clone(),
            info,
            position,
            None,
            trickplay_tile_cache.clone(),
            trickplay_generation,
            false,
            trickplay_tx.clone(),
        ));
    }

    loop {
        let timed = tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Some(ipc::MpvEvent::Position(secs)) => position = secs,
                    Some(ipc::MpvEvent::Pause(p)) => paused = p,
                    Some(ipc::MpvEvent::TrickplayNeed(seconds)) => {
                        if active {
                            if let Some(info) = opts.trickplay.clone() {
                            if let Some(task) = trickplay_task.take() {
                                task.abort();
                            }
                            trickplay_generation += 1;
                            trickplay_loading = true;
                            trickplay_task = Some(fetch_trickplay_window(
                                api.clone(), opts.item_id.clone(), opts.media_source_id.clone(),
                                info, seconds, current_trickplay.clone(), trickplay_tile_cache.clone(),
                                trickplay_generation, true,
                                trickplay_tx.clone(),
                            ));
                            }
                        }
                    }
                    Some(ipc::MpvEvent::TrickplayReady(fd)) => {
                        if let Some(buffers) = trickplay_buffers.as_mut() {
                            release_old_trickplay_buffer(buffers, fd);
                        }
                    }
                    Some(ipc::MpvEvent::Loaded(index)) => {
                        if let Some(entry) = entries.get(index) {
                            if active {
                                let payload = session_payload(
                                    &opts,
                                    media_source_id.as_deref(),
                                    (position * 10_000_000.0) as i64,
                                    paused,
                                    false,
                                );
                                let _ = api.report_stopped(payload).await;
                            }
                            if let Some(task) = trickplay_task.take() {
                                task.abort();
                            }
                            active = true;
                            opts = entry.options.clone();
                            media_source_id = entry.decision.media_source.id.clone();
                            position = opts.resume_ticks.unwrap_or(0) as f64 / 10_000_000.0;
                            paused = false;
                            current_trickplay = None;
                            trickplay_loading = false;
                            trickplay_generation = trickplay_generation.wrapping_add(1);
                            trickplay_tile_cache = Arc::new(tokio::sync::Mutex::new(
                                TrickplayTileCache::default(),
                            ));
                            if let Some(info) = opts
                                .trickplay
                                .clone()
                                .filter(|_| trickplay_buffers.is_some())
                            {
                                trickplay_loading = true;
                                trickplay_task = Some(fetch_trickplay_window(
                                    api.clone(),
                                    opts.item_id.clone(),
                                    opts.media_source_id.clone(),
                                    info,
                                    position,
                                    None,
                                    trickplay_tile_cache.clone(),
                                    trickplay_generation,
                                    false,
                                    trickplay_tx.clone(),
                                ));
                            }
                            let payload = session_payload(
                                &opts,
                                media_source_id.as_deref(),
                                (position * 10_000_000.0) as i64,
                                false,
                                true,
                            );
                            let _ = api.report_playing(payload).await;
                            next_report = tokio::time::Instant::now() + report_every;
                        }
                    }
                    Some(ipc::MpvEvent::Ended | ipc::MpvEvent::Error(_)) => {
                        if active {
                            let payload = session_payload(
                                &opts,
                                media_source_id.as_deref(),
                                (position * 10_000_000.0) as i64,
                                paused,
                                false,
                            );
                            let _ = api.report_stopped(payload).await;
                            active = false;
                        }
                        if let Some(task) = trickplay_task.take() {
                            task.abort();
                        }
                        trickplay_loading = false;
                        trickplay_generation = trickplay_generation.wrapping_add(1);
                    }
                    Some(ipc::MpvEvent::Closed) => break,
                    None => break,
                }
                false
            }
            _ = tokio::time::sleep_until(next_report) => true,
            result = trickplay_rx.recv(), if trickplay_loading => {
                let Some((generation, result)) = result else {
                    trickplay_loading = false;
                    continue;
                };
                if generation != trickplay_generation {
                    continue;
                }
                trickplay_loading = false;
                trickplay_task = None;
                match result {
                    Ok(window) => {
                        if let Some(buffers) = trickplay_buffers.as_mut() {
                            match publish_trickplay_window(&ipc_commands, buffers, &window).await {
                                Ok(()) => current_trickplay = Some(window),
                                Err(error) => eprintln!("trickplay publish failed: {error:#}"),
                            }
                        }
                    }
                    Err(error) => eprintln!("trickplay window failed: {error:#}"),
                }
                false
            }
        };

        if timed && active {
            let payload = session_payload(
                &opts,
                media_source_id.as_deref(),
                (position * 10_000_000.0) as i64,
                paused,
                false,
            );
            if let Err(e) = api.report_progress(payload).await {
                eprintln!("progress report failed: {e}");
            }
            next_report = tokio::time::Instant::now() + report_every;
        }

        if child.try_wait().ok().flatten().is_some() {
            break;
        }
    }

    if active {
        let payload = session_payload(
            &opts,
            media_source_id.as_deref(),
            (position * 10_000_000.0) as i64,
            paused,
            false,
        );
        let _ = api.report_stopped(payload).await;
    }
    api.emit_content_changed_if_current(generation);
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
    }
    let _ = child.wait().await;
    if let Some(task) = trickplay_task {
        task.abort();
    }
    let _ = std::fs::remove_file(socket_path);
    for (path, _) in playlist_files {
        let _ = std::fs::remove_file(path);
    }
    if let Some(dir) = trickplay_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Client;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;

        let mut request = Vec::new();
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        let header_end = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then_some(value)
            })
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        request.resize(header_end + content_length, 0);
        socket.read_exact(&mut request[header_end..]).await.unwrap();
        String::from_utf8(request).unwrap()
    }

    async fn respond_json(socket: &mut tokio::net::TcpStream, body: &str) {
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    fn api() -> Api {
        let (api, _) = Api::new(Client::new("https://example.test", "device".into()));
        api
    }

    fn item() -> BaseItemDto {
        BaseItemDto {
            id: Some("item".into()),
            ..Default::default()
        }
    }

    fn options() -> PlayOptions {
        PlayOptions {
            item_id: "item".into(),
            item_name: "Item".into(),
            media_source_id: "source".into(),
            title: "Item".into(),
            aid: None,
            sid: None,
            subtitle_off: false,
            external_subtitles: Vec::new(),
            resume_ticks: None,
            run_time_ticks: None,
            is_tv: false,
            series_name: None,
            season_name: None,
            container: None,
            play_method: PLAY_DIRECT_STREAM.into(),
            play_session_id: Some("play-session".into()),
            device_id: "device".into(),
            trickplay: None,
        }
    }

    #[test]
    fn direct_stream_is_not_reported_as_direct_play() {
        let source = MediaSourceInfo {
            id: Some("source".into()),
            supports_direct_stream: Some(true),
            ..Default::default()
        };

        let decision = stream_decision(&api(), &item(), &source, PLAY_DIRECT_STREAM, false);

        assert_eq!(decision.play_method, PLAY_DIRECT_STREAM);
        assert!(decision.url.contains("static=false"));
    }

    #[test]
    fn reports_the_negotiated_play_session_id() {
        let payload = session_payload(&options(), Some("source"), 42, false, false);

        assert_eq!(payload["PlaySessionId"], "play-session");
        assert_eq!(payload["PositionTicks"], 42);
    }

    #[test]
    fn season_playlist_file_contains_titles_before_entries_are_loaded() {
        let entry = |number: usize, title: &str| {
            let mut options = options();
            options.title = title.into();
            PlaylistEntry {
                decision: StreamDecision {
                    url: format!("https://server.test/episode-{number}"),
                    media_source: MediaSourceInfo::default(),
                    play_method: PLAY_DIRECT.into(),
                    play_session_id: None,
                    resumable_ticks: None,
                },
                options,
            }
        };
        let entries = [
            entry(1, "Episode 1"),
            entry(2, "Episode 2"),
            entry(3, "Episode\n3"),
        ];
        let before = playlist_contents(&entries, 0, 1);
        let after = playlist_contents(&entries, 2, 3);

        assert_eq!(
            before,
            "#EXTM3U\n#EXTINF:-1,Episode 1\nhttps://server.test/episode-1\n"
        );
        assert_eq!(
            after,
            "#EXTM3U\n#EXTINF:-1,Episode 3\nhttps://server.test/episode-3\n"
        );
    }

    #[test]
    fn subtitle_off_emits_sid_no_and_never_emits_selected_subtitle() {
        let mut opts = options();
        opts.aid = Some(7);
        opts.subtitle_off = true;
        opts.sid = Some(5);
        opts.resume_ticks = Some(125_000_000);
        let args = mpv_arguments(
            "https://server.test/video",
            "/tmp/mpv.sock",
            "fixture-auth",
            &opts,
            None,
            true,
        );

        assert_eq!(
            args,
            [
                "https://server.test/video",
                "--force-media-title=Item",
                "--input-ipc-server=/tmp/mpv.sock",
                "--http-header-fields=Authorization: fixture-auth",
                "--aid=7",
                "--sid=no",
                "--start=12.5",
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--sid=5"));
    }

    #[test]
    fn selected_subtitle_is_not_passed_as_an_mpv_track_id() {
        let mut opts = options();
        opts.sid = Some(5);
        let args = mpv_arguments(
            "https://server.test/video",
            "/tmp/mpv.sock",
            "fixture-auth",
            &opts,
            None,
            true,
        );

        assert!(!args.iter().any(|arg| arg.starts_with("--sid=")));
    }

    #[test]
    fn mpv_authorization_header_escapes_list_separators() {
        let args = mpv_arguments(
            "https://server.test/video",
            "/tmp/mpv.sock",
            "MediaBrowser Client=\"jellyfin-mpv\", Device=\"desktop\", DeviceId=\"id\", Version=\"0.1\", Token=\"fixture\"",
            &options(),
            None,
            true,
        );

        assert!(args.iter().any(|arg| {
            arg == "--http-header-fields=Authorization: MediaBrowser Client=\"jellyfin-mpv\"\\, Device=\"desktop\"\\, DeviceId=\"id\"\\, Version=\"0.1\"\\, Token=\"fixture\""
        }));
    }

    #[test]
    fn trickplay_adapter_is_loaded_only_when_available() {
        let mut opts = options();
        let without = mpv_arguments("video", "socket", "auth", &opts, None, true);
        assert!(!without.iter().any(|arg| arg.starts_with("--script=")));

        opts.trickplay = Some(TrickplayInfo::default());
        let with = mpv_arguments(
            "video",
            "socket",
            "auth",
            &opts,
            Some(Path::new("/tmp/jellyfin-trickplay")),
            true,
        );
        assert!(with
            .iter()
            .any(|arg| arg == "--script=/tmp/jellyfin-trickplay/thumbfast.lua"));
    }

    #[test]
    fn trickplay_buffers_are_anonymous_memory() {
        let buffers = create_trickplay_buffers().unwrap();
        let target =
            std::fs::read_link(format!("/proc/self/fd/{}", buffers.files[0].as_raw_fd())).unwrap();

        assert!(target
            .to_string_lossy()
            .contains("memfd:jellyfin-trickplay"));
        assert!(target.to_string_lossy().contains("(deleted)"));
    }

    #[test]
    fn trickplay_acknowledgement_releases_only_the_old_buffer() {
        let mut buffers = create_trickplay_buffers().unwrap();
        buffers.files[0].set_len(16).unwrap();
        buffers.files[1].set_len(16).unwrap();
        buffers.active = Some(1);
        let active_fd = buffers.files[1].as_raw_fd();

        release_old_trickplay_buffer(&mut buffers, active_fd);

        assert_eq!(buffers.files[0].metadata().unwrap().len(), 0);
        assert_eq!(buffers.files[1].metadata().unwrap().len(), 16);
    }

    #[test]
    fn trickplay_window_tracks_cursor_microbatches() {
        let window = TrickplayWindow {
            data: Arc::new(Vec::new()),
            first: 20,
            count: 50,
            total: 100,
            interval: 10_000,
            width: 320,
            height: 180,
            microbatch_frames: 10,
            focus_microbatch: 4,
        };

        assert!(window_covers(&window, 200.0));
        assert!(window_covers(&window, 690.0));
        assert!(!window_covers(&window, 700.0));
    }

    #[test]
    fn trickplay_tile_cache_obeys_its_memory_limit() {
        let mut cache = TrickplayTileCache::default();
        cache.insert(1, Arc::new(vec![0; 3 * 1024 * 1024]));
        cache.insert(2, Arc::new(vec![0; 3 * 1024 * 1024]));
        cache.insert(3, Arc::new(vec![0; 3 * 1024 * 1024]));

        assert!(cache.get(1).is_none());
        assert!(cache.get(2).is_some());
        assert!(cache.get(3).is_some());
    }

    #[test]
    fn trickplay_window_moves_one_microbatch_at_a_time() {
        let geometry = trickplay_geometry(&TrickplayInfo {
            width: Some(320),
            height: Some(180),
            interval: Some(10_000),
            tile_width: Some(10),
            tile_height: Some(10),
            tile_count: Some(10),
            thumbnail_count: Some(1_000),
            bandwidth: None,
        })
        .unwrap();
        let first = trickplay_window_plan(geometry, 2_200.0);
        let next = trickplay_window_plan(geometry, 2_420.0);

        assert_eq!(next.first - first.first, first.microbatch_frames);
        assert_eq!(
            first.count,
            first.microbatch_frames * TRICKPLAY_MICROBATCHES
        );
        assert!(first.count as usize * geometry.frame_bytes <= TRICKPLAY_WINDOW_BYTES);
    }

    #[test]
    fn trickplay_window_clamps_to_media_edges() {
        let geometry = trickplay_geometry(&TrickplayInfo {
            width: Some(320),
            height: Some(180),
            interval: Some(10_000),
            tile_width: Some(10),
            tile_height: Some(10),
            tile_count: Some(2),
            thumbnail_count: Some(123),
            bandwidth: None,
        })
        .unwrap();

        let start = trickplay_window_plan(geometry, 0.0);
        let end = trickplay_window_plan(geometry, 100_000.0);
        assert_eq!(start.first, 0);
        assert!(end.first + end.count <= geometry.total);
        assert!(end.focus_microbatch >= start.focus_microbatch);
    }

    #[test]
    fn reports_selected_jellyfin_track_indices() {
        let mut opts = options();
        opts.aid = Some(7);
        opts.sid = Some(5);
        let payload = session_payload(&opts, Some("source"), 0, false, true);

        assert_eq!(payload["AudioStreamIndex"], 7);
        assert_eq!(payload["SubtitleStreamIndex"], 5);
    }

    #[tokio::test]
    async fn negotiation_sends_user_and_selected_media_source() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            assert!(request.starts_with("POST /Items/item/PlaybackInfo HTTP/1.1"));
            assert!(request.to_ascii_lowercase().contains("authorization:"));
            assert!(!request.lines().next().unwrap().contains("fixture-token"));
            let body: serde_json::Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body["UserId"], "user-a");
            assert_eq!(body["MediaSourceId"], "source-a");
            assert_eq!(body["AudioStreamIndex"], 3);
            assert_eq!(body["SubtitleStreamIndex"], 5);
            respond_json(
                &mut socket,
                r#"{"PlaySessionId":"session-a","UserData":{"PlaybackPositionTicks":123000000},"MediaSources":[{"Id":"source-a","SupportsDirectPlay":true,"SupportsDirectStream":true}]}"#,
            )
            .await;
        });
        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("fixture-token".into());
        api.set_session(session);
        let mut item = item();
        item.media_sources = Some(vec![MediaSourceInfo {
            id: Some("source-a".into()),
            supports_direct_play: Some(true),
            ..Default::default()
        }]);

        let decision = tokio::time::timeout(
            Duration::from_secs(5),
            negotiate(&api, &item, Some(3), Some(5), false),
        )
        .await
        .expect("negotiation timed out")
        .unwrap();
        assert_eq!(decision.play_method, PLAY_DIRECT);
        assert_eq!(decision.play_session_id.as_deref(), Some("session-a"));
        assert_eq!(decision.resumable_ticks, Some(123000000));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn subtitle_capabilities_preserve_direct_play_for_movies_and_episodes() {
        for item_type in ["Movie", "Episode"] {
            for codec in ["srt", "ass", "pgssub"] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let request = read_http_request(&mut socket).await;
                    let body: serde_json::Value =
                        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                    assert_eq!(body["SubtitleStreamIndex"], 7);
                    assert_eq!(body["MediaSourceId"], "source");
                    assert!(body["DeviceProfile"]["SubtitleProfiles"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|profile| profile["Format"] == codec && profile["Method"] == "Embed"));
                    respond_json(
                        &mut socket,
                        r#"{"PlaySessionId":"selected-sub","MediaSources":[{"Id":"source","SupportsDirectPlay":true,"MediaStreams":[{"Type":"Subtitle","Index":7}]}]}"#,
                    )
                    .await;
                });
                let (api, _) = Api::new(Client::new(&base, "device".into()));
                let item: BaseItemDto = serde_json::from_value(json!({
                    "Id": "item", "Type": item_type,
                    "MediaSources": [{"Id": "source", "SupportsDirectPlay": true}]
                }))
                .unwrap();
                let decision = tokio::time::timeout(
                    Duration::from_secs(5),
                    negotiate(&api, &item, None, Some(7), false),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(decision.play_method, PLAY_DIRECT);
                assert!(decision.url.contains("static=true"));
                assert_eq!(decision.play_session_id.as_deref(), Some("selected-sub"));
                server.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn transcode_url_does_not_forward_server_api_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            respond_json(
                &mut socket,
                r#"{"PlaySessionId":"session-transcode","MediaSources":[{"Id":"source-transcode","SupportsDirectPlay":false,"SupportsDirectStream":false,"SupportsTranscoding":true,"TranscodingUrl":"/Videos/item/master.m3u8?ApiKey=server-secret"}]}"#,
            )
            .await;
        });
        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("fixture-token".into());
        api.set_session(session);
        let decision = tokio::time::timeout(
            Duration::from_secs(5),
            negotiate(&api, &item(), None, None, true),
        )
        .await
        .expect("negotiation timed out")
        .unwrap();

        assert_eq!(decision.play_method, PLAY_TRANSCODE);
        assert!(!decision.url.contains("ApiKey"));
        assert!(!decision.url.contains("server-secret"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ipc_reader_reports_position_pause_and_end_of_file() {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(ipc::reader(
            server,
            tx,
            None,
            Vec::new(),
            false,
            mpsc::channel(1).1,
        ));
        let (read_half, mut write_half) = client.into_split();
        let mut lines = tokio::io::BufReader::new(read_half).lines();
        for _ in 0..5 {
            assert!(lines.next_line().await.unwrap().is_some());
        }
        write_half
            .write_all(
                b"{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":12.5}\n{\"event\":\"property-change\",\"name\":\"pause\",\"data\":true}\n{\"event\":\"end-file\",\"reason\":\"eof\"}\n",
            )
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("loaded event timed out"),
            Some(ipc::MpvEvent::Loaded(0))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("position event timed out"),
            Some(ipc::MpvEvent::Position(position)) if position == 12.5
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("pause event timed out"),
            Some(ipc::MpvEvent::Pause(true))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("end event timed out"),
            Some(ipc::MpvEvent::Ended)
        ));
    }
}
