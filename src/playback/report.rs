use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::{stream, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::api::{Api, Session};

use super::ipc;
use super::negotiate::{
    build_ipc_config, prepare_playlist_entry_with, select_trickplay, split_episode_queue,
    DeferredEpisodeQueue, PendingPlaylistEpisode, PlayOptions, PlaylistEntry, TrackPreferences,
};
use super::process::{write_dynamic_playlist_file, PlaybackResources};
use super::trickplay::{
    fetch_trickplay_window, send_trickplay_clear, send_trickplay_info, trickplay_geometry,
    window_plan, TrickplayBuffers, TrickplayFetchRequest, TrickplayTarget, TrickplayTileCache,
    TrickplayWindow, TrickplayWindowPlan,
};

const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(10);
const HTTP_REPORT_TIMEOUT: Duration = Duration::from_secs(5);
const STOPPED_REPORT_TIMEOUT: Duration = Duration::from_millis(1200);
const GRACEFUL_QUIT_TIMEOUT: Duration = Duration::from_millis(1500);
const DEFERRED_BATCH_SIZE: usize = 8;
const DEFERRED_CONCURRENCY: usize = 4;

pub struct ReportContext {
    pub api: Api,
    pub session: Session,
    pub generation: u64,
    pub entries: HashMap<usize, PlaylistEntry>,
    pub initial_entry_id: usize,
    pub deferred: Option<DeferredEpisodeQueue>,
    pub rx: mpsc::Receiver<ipc::MpvEvent>,
    pub ipc_commands: mpsc::Sender<ipc::MpvCommand>,
    pub resources: PlaybackResources,
    pub trickplay_buffers: Option<TrickplayBuffers>,
    pub shutdown_rx: oneshot::Receiver<()>,
    pub finished_tx: Option<watch::Sender<bool>>,
}

/// Build a session payload for `/Sessions/Playing`, `/Progress`, and `/Stopped`.
pub fn session_payload(
    opts: &PlayOptions,
    media_source_id: Option<&str>,
    position_ticks: i64,
    is_paused: bool,
    is_start: bool,
) -> Value {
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

#[derive(Clone, Copy)]
enum ReportKind {
    Playing,
    Progress,
    Stopped,
}

impl ReportKind {
    fn path(self) -> &'static str {
        match self {
            Self::Playing => "/Sessions/Playing",
            Self::Progress => "/Sessions/Playing/Progress",
            Self::Stopped => "/Sessions/Playing/Stopped",
        }
    }

    fn timeout(self) -> Duration {
        match self {
            Self::Stopped => STOPPED_REPORT_TIMEOUT,
            Self::Playing | Self::Progress => HTTP_REPORT_TIMEOUT,
        }
    }
}

struct ReportMessage {
    kind: ReportKind,
    payload: Value,
}

struct SessionReporter {
    tx: Option<mpsc::Sender<ReportMessage>>,
    worker: tokio::task::JoinHandle<()>,
    api: Api,
    session: Session,
    generation: u64,
}

impl SessionReporter {
    fn spawn(api: Api, session: Session, generation: u64) -> Self {
        let (tx, mut rx) = mpsc::channel::<ReportMessage>(16);
        let worker_api = api.clone();
        let worker_session = session.clone();
        let worker = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Err(err) = post_session_report(
                    &worker_api,
                    &worker_session,
                    generation,
                    msg.kind,
                    msg.payload,
                )
                .await
                {
                    if matches!(msg.kind, ReportKind::Progress) {
                        eprintln!("progress report failed: {err}");
                    }
                }
            }
        });
        Self {
            tx: Some(tx),
            worker,
            api,
            session,
            generation,
        }
    }

    fn send_nonblocking(&self, kind: ReportKind, payload: Value) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(ReportMessage { kind, payload }).is_ok())
    }

    async fn finish(mut self, stopped_payload: Option<Value>) {
        let mut sent_via_queue = false;
        if let Some(payload) = stopped_payload.as_ref() {
            sent_via_queue = self.send_nonblocking(ReportKind::Stopped, payload.clone());
        }
        drop(self.tx.take());
        if tokio::time::timeout(STOPPED_REPORT_TIMEOUT, &mut self.worker)
            .await
            .is_err()
        {
            self.worker.abort();
            if let Some(payload) = stopped_payload {
                let _ = post_session_report(
                    &self.api,
                    &self.session,
                    self.generation,
                    ReportKind::Stopped,
                    payload,
                )
                .await;
            }
        } else if !sent_via_queue {
            if let Some(payload) = stopped_payload {
                let _ = post_session_report(
                    &self.api,
                    &self.session,
                    self.generation,
                    ReportKind::Stopped,
                    payload,
                )
                .await;
            }
        }
    }
}

async fn post_session_report(
    api: &Api,
    session: &Session,
    generation: u64,
    kind: ReportKind,
    payload: Value,
) -> Result<()> {
    tokio::time::timeout(kind.timeout(), async {
        match kind {
            ReportKind::Playing => api.report_playing_with(session, generation, payload).await,
            ReportKind::Progress => api.report_progress_with(session, generation, payload).await,
            ReportKind::Stopped => api.report_stopped_with(session, generation, payload).await,
        }
    })
    .await
    .with_context(|| format!("timed out posting {}", kind.path()))?
}

async fn wait_for_child_exit(
    child: &mut Option<tokio::process::Child>,
) -> std::io::Result<std::process::ExitStatus> {
    match child.as_mut() {
        Some(child) => child.wait().await,
        None => std::future::pending().await,
    }
}

struct TrickplayController {
    task: Option<tokio::task::JoinHandle<Result<TrickplayWindow>>>,
    manifest_task: Option<tokio::task::JoinHandle<Option<crate::api::models::TrickplayInfo>>>,
    current: Option<TrickplayWindow>,
    in_flight_plan: Option<(i64, i64)>,
    pending_prefetch: Option<f64>,
    tile_cache: Arc<tokio::sync::Mutex<TrickplayTileCache>>,
}

impl TrickplayController {
    fn new() -> Self {
        Self {
            task: None,
            manifest_task: None,
            current: None,
            in_flight_plan: None,
            pending_prefetch: None,
            tile_cache: Arc::new(tokio::sync::Mutex::new(TrickplayTileCache::default())),
        }
    }

    fn cancel(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(task) = self.manifest_task.take() {
            task.abort();
        }
        self.in_flight_plan = None;
        self.pending_prefetch = None;
    }

    fn reset_for_episode(&mut self, buffers: Option<&mut TrickplayBuffers>) {
        self.cancel();
        self.current = None;
        // Keep `tile_cache` warm across episode switches alongside disk cache.
        if let Some(buffers) = buffers {
            buffers.clear_queued();
        }
    }

    async fn publish_metadata_or_fetch(&mut self, ctx: &ReportContext, opts: &PlayOptions) {
        if ctx.trickplay_buffers.is_none() {
            return;
        }
        if let Some(info) = opts.trickplay.as_ref() {
            let _ = send_trickplay_info(&ctx.ipc_commands, info).await;
            return;
        }
        if !opts.trickplay_pending || opts.item_id.is_empty() {
            return;
        }
        if let Some(task) = self.manifest_task.take() {
            task.abort();
        }
        let (api, session, session_gen, item_id, source_id) = (
            ctx.api.clone(),
            ctx.session.clone(),
            ctx.generation,
            opts.item_id.clone(),
            opts.media_source_id.clone(),
        );
        self.manifest_task = Some(tokio::spawn(async move {
            api.item_with(&session, session_gen, &item_id, "Trickplay")
                .await
                .ok()
                .and_then(|item| select_trickplay(&item, Some(&source_id)))
        }));
    }

    fn start_plan(
        &mut self,
        ctx: &ReportContext,
        opts: &PlayOptions,
        plan: TrickplayWindowPlan,
        debounce: bool,
    ) {
        let Some(info) = opts.trickplay.clone() else {
            return;
        };
        let Ok(geometry) = trickplay_geometry(&info) else {
            return;
        };
        let same = self
            .current
            .as_ref()
            .is_some_and(|w| w.first == plan.first && w.count == plan.count);
        if same || self.in_flight_plan == Some((plan.first, plan.count)) {
            return;
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.in_flight_plan = Some((plan.first, plan.count));
        self.task = Some(fetch_trickplay_window(TrickplayFetchRequest {
            api: ctx.api.clone(),
            session: ctx.session.clone(),
            session_generation: ctx.generation,
            target: TrickplayTarget {
                item_id: opts.item_id.clone(),
                media_source_id: opts.media_source_id.clone(),
                info,
            },
            geometry,
            plan,
            previous: self.current.clone(),
            tile_cache: self.tile_cache.clone(),
            debounce,
        }));
    }

    fn handle_need(&mut self, ctx: &ReportContext, opts: &PlayOptions, seconds: f64) {
        let Some(geom) = opts
            .trickplay
            .as_ref()
            .and_then(|i| trickplay_geometry(i).ok())
        else {
            return;
        };
        let covered = self.current.as_ref().is_some_and(|w| w.covers(seconds));
        self.pending_prefetch = (!covered).then_some(seconds);
        let debounce = covered || self.task.is_some();
        self.start_plan(ctx, opts, window_plan(geom, seconds, covered), debounce);
    }
}

#[derive(Clone, Copy)]
enum BatchDirection {
    Append,
    Prepend,
}

struct DeferredBatch {
    direction: BatchDirection,
    entries: Vec<(usize, PlaylistEntry)>,
    playlist_file: PathBuf,
}

async fn recv_deferred_batch(
    rx: &mut Option<mpsc::Receiver<DeferredBatch>>,
) -> Option<DeferredBatch> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn chunk_after_episodes(
    mut after: Vec<PendingPlaylistEpisode>,
) -> Vec<Vec<PendingPlaylistEpisode>> {
    let mut chunks = Vec::new();
    if after.is_empty() {
        return chunks;
    }
    // Negotiate the immediate next episode by itself first so "Next" / EOF is ready ASAP.
    let rest = after.split_off(1);
    chunks.push(after);
    let mut iter = rest.into_iter();
    loop {
        let batch: Vec<_> = iter.by_ref().take(DEFERRED_BATCH_SIZE).collect();
        if batch.is_empty() {
            break;
        }
        chunks.push(batch);
    }
    chunks
}

fn chunk_before_episodes(
    mut before: Vec<PendingPlaylistEpisode>,
) -> Vec<Vec<PendingPlaylistEpisode>> {
    // Emit chunks from closest-to-start backwards, keeping each chunk in ascending order
    // so repeated `loadlist <file> insert-at 0` builds the exact original playlist order.
    let mut chunks = Vec::new();
    if before.is_empty() {
        return chunks;
    }
    let last = before.split_off(before.len() - 1);
    chunks.push(last);
    while !before.is_empty() {
        let split_at = before.len().saturating_sub(DEFERRED_BATCH_SIZE);
        let chunk = before.split_off(split_at);
        chunks.push(chunk);
    }
    chunks
}

async fn negotiate_deferred_chunk(
    api: &Api,
    session: &Session,
    generation: u64,
    tracks: &TrackPreferences,
    chunk: Vec<PendingPlaylistEpisode>,
) -> Vec<(usize, PlaylistEntry)> {
    stream::iter(chunk)
        .map(|pending| {
            let api = api.clone();
            let session = session.clone();
            let tracks = tracks.clone();
            async move {
                if api.generation() != generation {
                    return None;
                }
                match prepare_playlist_entry_with(
                    &api,
                    &session,
                    generation,
                    pending.item,
                    &tracks,
                    None,
                    false,
                )
                .await
                {
                    Ok(entry) => Some((pending.entry_id, entry)),
                    Err(err) => {
                        eprintln!("deferred episode negotiation failed: {err:#}");
                        None
                    }
                }
            }
        })
        .buffered(DEFERRED_CONCURRENCY)
        .filter_map(|item| async move { item })
        .collect()
        .await
}

fn spawn_deferred_episode_loader(
    api: Api,
    session: Session,
    generation: u64,
    deferred: DeferredEpisodeQueue,
    runtime_dir: PathBuf,
) -> (mpsc::Receiver<DeferredBatch>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(4);
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let handle = tokio::spawn(async move {
        if api.generation() != generation || tx.is_closed() {
            return;
        }
        let mut series_id = deferred.series_id.filter(|id| !id.is_empty());
        let mut season_id = deferred.season_id.filter(|id| !id.is_empty());
        if series_id.is_none() || (!deferred.play_whole_series && season_id.is_none()) {
            if let Ok(item) = api
                .item_with(
                    &session,
                    generation,
                    &deferred.episode_id,
                    "SeriesId,SeasonId",
                )
                .await
            {
                series_id = series_id.or(item.series_id.filter(|id| !id.is_empty()));
                season_id = season_id.or(item.season_id.filter(|id| !id.is_empty()));
            }
        }
        let target_season = (!deferred.play_whole_series)
            .then_some(season_id.as_deref())
            .flatten();
        let Some(sid) = series_id
            .as_deref()
            .filter(|_| deferred.play_whole_series || target_season.is_some())
        else {
            return;
        };
        let Ok(episodes) = api
            .episodes_for_playback_with(&session, generation, sid, target_season)
            .await
        else {
            return;
        };
        let (before, after) = split_episode_queue(
            episodes,
            &deferred.episode_id,
            deferred.play_whole_series,
            1,
        );

        let mut seq = 0usize;
        let batches: Vec<(BatchDirection, Vec<PendingPlaylistEpisode>)> =
            chunk_after_episodes(after)
                .into_iter()
                .map(|chunk| (BatchDirection::Append, chunk))
                .chain(
                    chunk_before_episodes(before)
                        .into_iter()
                        .map(|chunk| (BatchDirection::Prepend, chunk)),
                )
                .collect();

        for (direction, chunk) in batches {
            if api.generation() != generation || tx.is_closed() {
                break;
            }
            let negotiated =
                negotiate_deferred_chunk(&api, &session, generation, &deferred.tracks, chunk).await;
            if negotiated.is_empty() || api.generation() != generation || tx.is_closed() {
                continue;
            }
            seq += 1;
            let label = match direction {
                BatchDirection::Append => "after",
                BatchDirection::Prepend => "before",
            };
            let plain_entries: Vec<PlaylistEntry> =
                negotiated.iter().map(|(_, entry)| entry.clone()).collect();
            let dir = runtime_dir.clone();
            let playlist_file = match tokio::task::spawn_blocking(move || {
                write_dynamic_playlist_file(&dir, unique, seq, label, &plain_entries)
            })
            .await
            {
                Ok(Ok(path)) => path,
                Ok(Err(err)) => {
                    eprintln!("failed writing deferred playlist batch: {err:#}");
                    continue;
                }
                Err(_) => break,
            };

            if tx
                .send(DeferredBatch {
                    direction,
                    entries: negotiated,
                    playlist_file: playlist_file.clone(),
                })
                .await
                .is_err()
            {
                let _ = std::fs::remove_file(&playlist_file);
                break;
            }
        }
    });
    (rx, handle)
}

pub async fn report_loop(mut ctx: ReportContext) {
    let reporter = SessionReporter::spawn(ctx.api.clone(), ctx.session.clone(), ctx.generation);
    let mut active = true;
    let initial_entry = ctx
        .entries
        .get_mut(&ctx.initial_entry_id)
        .expect("initial entry must exist");
    let initial_resume_ticks = initial_entry.options.resume_ticks.take();
    let mut opts = initial_entry.options.clone();
    let mut media_source_id = initial_entry.decision.media_source.id.clone();
    let mut position = initial_resume_ticks.unwrap_or(0) as f64 / 10_000_000.0;
    let mut paused = false;
    let mut next_report = tokio::time::Instant::now() + PROGRESS_REPORT_INTERVAL;

    let (mut deferred_rx, mut deferred_task) = match ctx.deferred.take() {
        Some(deferred) => {
            let (rx, task) = spawn_deferred_episode_loader(
                ctx.api.clone(),
                ctx.session.clone(),
                ctx.generation,
                deferred,
                ctx.resources.runtime_dir(),
            );
            (Some(rx), Some(task))
        }
        None => (None, None),
    };

    reporter.send_nonblocking(
        ReportKind::Playing,
        session_payload(
            &opts,
            media_source_id.as_deref(),
            (position * 10_000_000.0) as i64,
            false,
            true,
        ),
    );

    let mut trickplay = TrickplayController::new();
    trickplay.publish_metadata_or_fetch(&ctx, &opts).await;

    loop {
        tokio::select! {
            _ = &mut ctx.shutdown_rx => {
                handle_shutdown_grace(
                    &mut ctx,
                    &mut active,
                    &mut position,
                    &mut paused,
                ).await;
                break;
            }
            _ = wait_for_child_exit(&mut ctx.resources.child) => {
                ctx.resources.clear_child();
                while let Ok(ev) = ctx.rx.try_recv() {
                    apply_tail_event(ev, &mut active, &mut position, &mut paused);
                }
                break;
            }
            batch = recv_deferred_batch(&mut deferred_rx), if deferred_rx.is_some() => {
                match batch {
                    Some(batch) => {
                        let is_before = matches!(batch.direction, BatchDirection::Prepend);
                        ctx.resources
                            .track_playlist_file(batch.playlist_file.clone(), is_before);
                        let playlist_file = batch.playlist_file.to_string_lossy().into_owned();
                        let mut ipc_entries = Vec::with_capacity(batch.entries.len());
                        for (entry_id, entry) in batch.entries {
                            ipc_entries.push((entry_id, build_ipc_config(&entry, false)));
                            ctx.entries.insert(entry_id, entry);
                        }
                        let cmd = match batch.direction {
                            BatchDirection::Append => ipc::MpvCommand::AppendPlaylist {
                                entries: ipc_entries,
                                playlist_file,
                            },
                            BatchDirection::Prepend => ipc::MpvCommand::PrependPlaylist {
                                entries: ipc_entries,
                                playlist_file,
                            },
                        };
                        let _ = ctx.ipc_commands.send(cmd).await;
                    }
                    None => deferred_rx = None,
                }
            }
            ev = ctx.rx.recv() => {
                let Some(ev) = ev else {
                    break;
                };
                match ev {
                    ipc::MpvEvent::Position(secs) => position = secs,
                    ipc::MpvEvent::Pause(p) => paused = p,
                    ipc::MpvEvent::TrickplayNeed(seconds) => {
                        if active && ctx.trickplay_buffers.is_some() && opts.trickplay.is_some() {
                            trickplay.handle_need(&ctx, &opts, seconds);
                        }
                    }
                    ipc::MpvEvent::TrickplayReady(fd) => {
                        let mut prefetch_secs = None;
                        if let Some(buffers) = ctx.trickplay_buffers.as_mut() {
                            if let Some(queued) = buffers.acknowledge(fd).await {
                                if active && opts.trickplay.is_some() {
                                    match buffers
                                        .publish_or_queue(&ctx.ipc_commands, queued.clone())
                                        .await
                                    {
                                        Ok(true) => trickplay.current = Some(queued),
                                        Ok(false) => {}
                                        Err(error) => eprintln!("trickplay publish failed: {error:#}"),
                                    }
                                }
                            } else if active && trickplay.task.is_none() {
                                prefetch_secs = trickplay.pending_prefetch.take();
                            }
                        }
                        if let Some(secs) = prefetch_secs {
                            if let Some(geom) = opts
                                .trickplay
                                .as_ref()
                                .and_then(|i| trickplay_geometry(i).ok())
                            {
                                trickplay.start_plan(
                                    &ctx,
                                    &opts,
                                    window_plan(geom, secs, true),
                                    false,
                                );
                            }
                        }
                    }
                    ipc::MpvEvent::Loaded(entry_id) => {
                        let Some(entry) = ctx.entries.get_mut(&entry_id) else {
                            continue;
                        };
                        if active {
                            reporter.send_nonblocking(
                                ReportKind::Stopped,
                                session_payload(
                                    &opts,
                                    media_source_id.as_deref(),
                                    (position * 10_000_000.0) as i64,
                                    paused,
                                    false,
                                ),
                            );
                        }
                        trickplay.reset_for_episode(ctx.trickplay_buffers.as_mut());
                        if ctx.trickplay_buffers.is_some() {
                            send_trickplay_clear(&ctx.ipc_commands).await;
                        }
                        active = true;
                        let resume_ticks = entry.options.resume_ticks.take();
                        opts = entry.options.clone();
                        media_source_id = entry.decision.media_source.id.clone();
                        position = resume_ticks.unwrap_or(0) as f64 / 10_000_000.0;
                        paused = false;
                        trickplay.publish_metadata_or_fetch(&ctx, &opts).await;
                        reporter.send_nonblocking(
                            ReportKind::Playing,
                            session_payload(
                                &opts,
                                media_source_id.as_deref(),
                                (position * 10_000_000.0) as i64,
                                false,
                                true,
                            ),
                        );
                        next_report = tokio::time::Instant::now() + PROGRESS_REPORT_INTERVAL;
                    }
                    ipc::MpvEvent::Ended => {
                        if active {
                            reporter.send_nonblocking(
                                ReportKind::Stopped,
                                session_payload(
                                    &opts,
                                    media_source_id.as_deref(),
                                    (position * 10_000_000.0) as i64,
                                    paused,
                                    false,
                                ),
                            );
                            active = false;
                        }
                        trickplay.reset_for_episode(ctx.trickplay_buffers.as_mut());
                    }
                    ipc::MpvEvent::Error(reason) => {
                        eprintln!("mpv playback error: {reason}");
                        if active {
                            reporter.send_nonblocking(
                                ReportKind::Stopped,
                                session_payload(
                                    &opts,
                                    media_source_id.as_deref(),
                                    (position * 10_000_000.0) as i64,
                                    paused,
                                    false,
                                ),
                            );
                            active = false;
                        }
                        trickplay.reset_for_episode(ctx.trickplay_buffers.as_mut());
                    }
                    ipc::MpvEvent::Closed => break,
                }
            }
            _ = tokio::time::sleep_until(next_report) => {
                if active {
                    reporter.send_nonblocking(
                        ReportKind::Progress,
                        session_payload(
                            &opts,
                            media_source_id.as_deref(),
                            (position * 10_000_000.0) as i64,
                            paused,
                            false,
                        ),
                    );
                }
                next_report = tokio::time::Instant::now() + PROGRESS_REPORT_INTERVAL;
            }
            manifest = async { trickplay.manifest_task.as_mut().unwrap().await }, if trickplay.manifest_task.is_some() => {
                trickplay.manifest_task = None;
                opts.trickplay_pending = false;
                if active {
                    if let Ok(Some(info)) = manifest {
                        opts.trickplay = Some(info.clone());
                        if ctx.trickplay_buffers.is_some() {
                            let _ = send_trickplay_info(&ctx.ipc_commands, &info).await;
                        }
                    }
                }
            }
            result = async { trickplay.task.as_mut().unwrap().await }, if trickplay.task.is_some() => {
                trickplay.task = None;
                trickplay.in_flight_plan = None;
                match result {
                    Ok(Ok(window)) => {
                        if let Some(buffers) = ctx.trickplay_buffers.as_mut() {
                            match buffers.publish_or_queue(&ctx.ipc_commands, window.clone()).await {
                                Ok(true) => trickplay.current = Some(window),
                                Ok(false) => {}
                                Err(error) => eprintln!("trickplay publish failed: {error:#}"),
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        trickplay.pending_prefetch = None;
                        eprintln!("trickplay window failed: {error:#}");
                    }
                    Err(_) => {}
                }
            }
        }
    }

    if let Some(task) = deferred_task.take() {
        task.abort();
    }
    if let Some(mut rx) = deferred_rx.take() {
        rx.close();
        while let Ok(batch) = rx.try_recv() {
            let _ = std::fs::remove_file(&batch.playlist_file);
        }
    }
    trickplay.cancel();
    ctx.resources.terminate_and_reap().await;

    let final_stopped = active.then(|| {
        session_payload(
            &opts,
            media_source_id.as_deref(),
            (position * 10_000_000.0) as i64,
            paused,
            false,
        )
    });
    reporter.finish(final_stopped).await;
    ctx.api.emit_content_changed_if_current(ctx.generation);

    drop(ctx.trickplay_buffers);
    drop(ctx.resources);
    if let Some(tx) = ctx.finished_tx {
        let _ = tx.send(true);
    }
}

async fn handle_shutdown_grace(
    ctx: &mut ReportContext,
    active: &mut bool,
    position: &mut f64,
    paused: &mut bool,
) {
    let _ = tokio::time::timeout(
        Duration::from_millis(200),
        ctx.ipc_commands.send(ipc::MpvCommand::Quit),
    )
    .await;

    let deadline = tokio::time::Instant::now() + GRACEFUL_QUIT_TIMEOUT;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = wait_for_child_exit(&mut ctx.resources.child) => {
                ctx.resources.clear_child();
                while let Ok(ev) = ctx.rx.try_recv() {
                    apply_tail_event(ev, active, position, paused);
                }
                break;
            }
            ev = ctx.rx.recv() => {
                match ev {
                    Some(ipc::MpvEvent::Closed) | None => break,
                    Some(other) => {
                        apply_tail_event(other, active, position, paused);
                        if !*active && ctx.resources.child.is_none() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn apply_tail_event(ev: ipc::MpvEvent, active: &mut bool, position: &mut f64, paused: &mut bool) {
    match ev {
        ipc::MpvEvent::Position(secs) => *position = secs,
        ipc::MpvEvent::Pause(p) => *paused = p,
        ipc::MpvEvent::Ended | ipc::MpvEvent::Error(_) => {
            *active = false;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{MediaSourceInfo, TrickplayInfo};
    use crate::api::{ApiEvent, Client};
    use crate::playback::negotiate::{StreamDecision, PLAY_DIRECT_STREAM};
    use crate::playback::trickplay::create_trickplay_buffers;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_http_request(socket: &mut TcpStream) -> (String, Value) {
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
        let line = headers.lines().next().unwrap().to_string();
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
        let body = if content_length == 0 {
            Value::Null
        } else {
            serde_json::from_slice(&request[header_end..]).unwrap()
        };
        (line, body)
    }

    async fn respond_empty(socket: &mut TcpStream) {
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    }

    fn options(item_id: &str, trickplay: Option<TrickplayInfo>) -> PlayOptions {
        PlayOptions {
            item_id: item_id.into(),
            media_source_id: format!("src-{item_id}"),
            title: item_id.into(),
            aid: None,
            sid: None,
            subtitle_off: false,
            external_subtitles: Vec::new(),
            resume_ticks: None,
            play_method: PLAY_DIRECT_STREAM.into(),
            play_session_id: Some("play-session".into()),
            trickplay,
            trickplay_pending: false,
        }
    }

    fn entry(item_id: &str, trickplay: Option<TrickplayInfo>) -> PlaylistEntry {
        PlaylistEntry {
            decision: StreamDecision {
                url: format!("https://example.test/{item_id}"),
                media_source: MediaSourceInfo {
                    id: Some(format!("src-{item_id}")),
                    ..Default::default()
                },
                play_method: PLAY_DIRECT_STREAM.into(),
                play_session_id: Some("play-session".into()),
                resumable_ticks: None,
            },
            options: options(item_id, trickplay),
        }
    }

    #[test]
    fn reports_the_negotiated_play_session_id() {
        let payload = session_payload(&options("item", None), Some("source"), 42, false, false);

        assert_eq!(payload["PlaySessionId"], "play-session");
        assert_eq!(payload["PositionTicks"], 42);
    }

    #[test]
    fn reports_selected_jellyfin_track_indices() {
        let mut opts = options("item", None);
        opts.aid = Some(7);
        opts.sid = Some(5);
        let payload = session_payload(&opts, Some("source"), 0, false, true);

        assert_eq!(payload["AudioStreamIndex"], 7);
        assert_eq!(payload["SubtitleStreamIndex"], 5);
    }

    #[tokio::test]
    async fn report_loop_sends_start_transition_trickplay_clear_and_stop() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let reports = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (line, body) = read_http_request(&mut socket).await;
                respond_empty(&mut socket).await;
                seen.push((line, body));
            }
            seen
        });

        let (api, mut api_events) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session.clone());
        let generation = api.generation();

        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, mut finished_rx) = watch::channel(false);

        let resources = PlaybackResources::new(
            std::env::temp_dir().join("nonexistent-report-test.sock"),
            Vec::new(),
            None,
            None,
        );
        let trickplay_buffers = create_trickplay_buffers().unwrap();

        let loop_handle = tokio::spawn(report_loop(ReportContext {
            api: api.clone(),
            session,
            generation,
            entries: HashMap::from([(0, entry("ep1", None)), (1, entry("ep2", None))]),
            initial_entry_id: 0,
            deferred: None,
            rx: ev_rx,
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers,
            shutdown_rx,
            finished_tx: Some(finished_tx),
        }));

        ev_tx.send(ipc::MpvEvent::Position(12.5)).await.unwrap();
        ev_tx.send(ipc::MpvEvent::Loaded(1)).await.unwrap();

        // Transitioning to ep2 (no trickplay) must emit jellyfin-trickplay-clear.
        let clear_cmd = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match clear_cmd {
            ipc::MpvCommand::ScriptMessageTo { target, args } => {
                assert_eq!(target, "thumbfast");
                assert_eq!(args, vec!["jellyfin-trickplay-clear"]);
            }
            _ => panic!("expected trickplay clear command"),
        }

        ev_tx.send(ipc::MpvEvent::Position(3.0)).await.unwrap();
        let _ = shutdown_tx.send(());

        let quit_cmd = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(quit_cmd, ipc::MpvCommand::Quit));
        ev_tx.send(ipc::MpvEvent::Closed).await.unwrap();

        tokio::time::timeout(Duration::from_secs(3), finished_rx.wait_for(|done| *done))
            .await
            .unwrap()
            .unwrap();
        loop_handle.await.unwrap();

        let seen = reports.await.unwrap();
        assert!(seen[0].0.starts_with("POST /Sessions/Playing "));
        assert_eq!(seen[0].1["ItemId"], "ep1");

        assert!(seen[1].0.starts_with("POST /Sessions/Playing/Stopped "));
        assert_eq!(seen[1].1["ItemId"], "ep1");
        assert_eq!(seen[1].1["PositionTicks"], 125_000_000);

        assert!(seen[2].0.starts_with("POST /Sessions/Playing "));
        assert_eq!(seen[2].1["ItemId"], "ep2");

        assert!(seen[3].0.starts_with("POST /Sessions/Playing/Stopped "));
        assert_eq!(seen[3].1["ItemId"], "ep2");
        assert_eq!(seen[3].1["PositionTicks"], 30_000_000);

        assert!(matches!(
            api_events.try_recv(),
            Ok(ApiEvent::ContentChanged)
        ));
    }

    #[tokio::test]
    async fn report_loop_ignores_stale_generation_on_content_changed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = read_http_request(&mut socket).await;
                respond_empty(&mut socket).await;
            }
        });

        let (api, mut api_events) = Api::new(Client::new(&base, "device".into()));
        let (session, generation) = api.snapshot_with_generation();
        // Switch session before playback ends -> generation becomes stale.
        api.set_session(session.clone());

        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, mut finished_rx) = watch::channel(false);
        let resources = PlaybackResources::new(
            std::env::temp_dir().join("nonexistent-stale-gen.sock"),
            Vec::new(),
            None,
            None,
        );

        let handle = tokio::spawn(report_loop(ReportContext {
            api: api.clone(),
            session,
            generation,
            entries: HashMap::from([(0, entry("ep1", None))]),
            initial_entry_id: 0,
            deferred: None,
            rx: ev_rx,
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers: None,
            shutdown_rx,
            finished_tx: Some(finished_tx),
        }));

        ev_tx.send(ipc::MpvEvent::Closed).await.unwrap();
        finished_rx.wait_for(|done| *done).await.unwrap();
        handle.await.unwrap();

        assert!(api_events.try_recv().is_err());
    }

    #[tokio::test]
    async fn report_loop_stays_responsive_when_http_server_hangs() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let _hang_server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let (session, generation) = api.snapshot_with_generation();
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, mut finished_rx) = watch::channel(false);
        let resources = PlaybackResources::new(
            std::env::temp_dir().join("nonexistent-hang-test.sock"),
            Vec::new(),
            None,
            None,
        );
        let trickplay_buffers = create_trickplay_buffers().unwrap();

        let handle = tokio::spawn(report_loop(ReportContext {
            api,
            session,
            generation,
            entries: HashMap::from([(0, entry("ep1", None)), (1, entry("ep2", None))]),
            initial_entry_id: 0,
            deferred: None,
            rx: ev_rx,
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers,
            shutdown_rx,
            finished_tx: Some(finished_tx),
        }));

        // Even with /Sessions/Playing hung, IPC events & transitions process immediately.
        ev_tx.send(ipc::MpvEvent::Position(5.0)).await.unwrap();
        ev_tx.send(ipc::MpvEvent::Loaded(1)).await.unwrap();
        let clear_cmd = tokio::time::timeout(Duration::from_millis(500), cmd_rx.recv())
            .await
            .expect("IPC stalled behind hung HTTP report")
            .unwrap();
        assert!(matches!(clear_cmd, ipc::MpvCommand::ScriptMessageTo { .. }));

        let exit_start = std::time::Instant::now();
        ev_tx.send(ipc::MpvEvent::Closed).await.unwrap();
        tokio::time::timeout(Duration::from_secs(4), finished_rx.wait_for(|done| *done))
            .await
            .unwrap()
            .unwrap();
        handle.await.unwrap();
        assert!(exit_start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn deferred_chunking_prioritizes_adjacent_episodes_and_preserves_exact_order() {
        let make = |id: usize| PendingPlaylistEpisode {
            entry_id: id,
            item: crate::api::models::BaseItemDto {
                id: Some(format!("ep-{id}")),
                ..Default::default()
            },
        };
        let before: Vec<_> = (0..11).map(make).collect();
        let after: Vec<_> = (12..23).map(make).collect();

        let after_chunks = chunk_after_episodes(after);
        assert_eq!(after_chunks[0].len(), 1);
        assert_eq!(after_chunks[0][0].entry_id, 12);

        let before_chunks = chunk_before_episodes(before);
        assert_eq!(before_chunks[0].len(), 1);
        assert_eq!(before_chunks[0][0].entry_id, 10);

        // Simulate mpv playlist starting at [11], appending after_chunks, then prepending before_chunks.
        let mut simulated = vec![11usize];
        for chunk in after_chunks {
            simulated.extend(chunk.into_iter().map(|e| e.entry_id));
        }
        for chunk in before_chunks {
            let ids: Vec<usize> = chunk.into_iter().map(|e| e.entry_id).collect();
            simulated.splice(0..0, ids);
        }
        assert_eq!(simulated, (0..23).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn report_loop_lazily_negotiates_after_then_before_and_cleans_up_temp_playlists() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut negotiated_order = Vec::new();
            let mut reported_items = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                let (line, body) = read_http_request(&mut socket).await;
                if line.starts_with("GET /Shows/series-1/Episodes") {
                    let resp = r#"{"Items":[{"Id":"ep-3","Name":"Three","Type":"Episode","IndexNumber":3},{"Id":"ep-1","Name":"One","Type":"Episode","IndexNumber":1},{"Id":"ep-2","Name":"Two","Type":"Episode","IndexNumber":2}]}"#;
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                resp.len(),
                                resp
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if line.starts_with("POST /Items/ep-3/PlaybackInfo") {
                    negotiated_order.push("ep-3".to_string());
                    let resp = r#"{"PlaySessionId":"s3","MediaSources":[{"Id":"src-3","SupportsDirectPlay":true}]}"#;
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                resp.len(),
                                resp
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if line.starts_with("POST /Items/ep-1/PlaybackInfo") {
                    negotiated_order.push("ep-1".to_string());
                    let resp = r#"{"PlaySessionId":"s1","MediaSources":[{"Id":"src-1","SupportsDirectPlay":true}]}"#;
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                resp.len(),
                                resp
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if line.starts_with("POST /Sessions/Playing") {
                    if let Some(id) = body.get("ItemId").and_then(Value::as_str) {
                        reported_items.push((line, id.to_string()));
                    }
                    respond_empty(&mut socket).await;
                    if reported_items.len() >= 4 {
                        break;
                    }
                } else {
                    respond_empty(&mut socket).await;
                }
            }
            (negotiated_order, reported_items)
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session.clone());
        let generation = api.generation();

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("plenka-lazy-{unique}"));
        crate::playback::process::create_private_dir(&dir).unwrap();
        let resources =
            PlaybackResources::new(dir.join("mpv.sock"), Vec::new(), None, Some(dir.clone()));

        let deferred = DeferredEpisodeQueue {
            episode_id: "ep-2".into(),
            series_id: Some("series-1".into()),
            season_id: Some("season-1".into()),
            play_whole_series: false,
            tracks: TrackPreferences::default(),
        };

        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, mut finished_rx) = watch::channel(false);

        let handle = tokio::spawn(report_loop(ReportContext {
            api,
            session,
            generation,
            entries: HashMap::from([(0, entry("ep-2", None))]),
            initial_entry_id: 0,
            deferred: Some(deferred),
            rx: ev_rx,
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers: None,
            shutdown_rx,
            finished_tx: Some(finished_tx),
        }));

        // First IPC command must append ep-3 (entry_id = 2).
        let append_cmd = tokio::time::timeout(Duration::from_secs(3), cmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let after_path = match append_cmd {
            ipc::MpvCommand::AppendPlaylist {
                entries,
                playlist_file,
            } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].0, 2);
                assert!(std::path::Path::new(&playlist_file).exists());
                PathBuf::from(playlist_file)
            }
            other => panic!("expected AppendPlaylist, got {other:?}"),
        };

        // Second IPC command must prepend ep-1 (entry_id = 1).
        let prepend_cmd = tokio::time::timeout(Duration::from_secs(3), cmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let before_path = match prepend_cmd {
            ipc::MpvCommand::PrependPlaylist {
                entries,
                playlist_file,
            } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].0, 1);
                assert!(std::path::Path::new(&playlist_file).exists());
                PathBuf::from(playlist_file)
            }
            other => panic!("expected PrependPlaylist, got {other:?}"),
        };

        // Transition onto the lazily-negotiated ep-3 (entry_id = 2) and close.
        ev_tx.send(ipc::MpvEvent::Loaded(2)).await.unwrap();
        ev_tx.send(ipc::MpvEvent::Position(4.0)).await.unwrap();
        ev_tx.send(ipc::MpvEvent::Closed).await.unwrap();

        tokio::time::timeout(Duration::from_secs(3), finished_rx.wait_for(|done| *done))
            .await
            .unwrap()
            .unwrap();
        handle.await.unwrap();

        assert!(!after_path.exists(), "after m3u8 must be cleaned up");
        assert!(!before_path.exists(), "before m3u8 must be cleaned up");
        assert!(!dir.exists(), "fallback dir must be cleaned up");

        let (negotiated_order, reported_items) =
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(negotiated_order, vec!["ep-3", "ep-1"]);
        assert_eq!(reported_items[0].1, "ep-2");
        assert_eq!(reported_items[1].1, "ep-2");
        assert_eq!(reported_items[2].1, "ep-3");
        assert_eq!(reported_items[3].1, "ep-3");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn report_loop_lazy_trickplay_zero_startup_single_tile_hover_and_cache_reuse() {
        use crate::api::session_contract_tests::{read_request, respond};
        use std::sync::Mutex;

        let pb =
            gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 3200, 1800).unwrap();
        pb.fill(0x3366_99ff);
        let tile_jpeg = Arc::new(pb.save_to_bufferv("jpeg", &[]).unwrap());
        let item_id = format!("ep-tp-{}", std::process::id());
        let source_id = format!("src-{item_id}");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fetched_tiles: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (fetched_srv, jpeg_srv, item_srv, source_srv) = (
            fetched_tiles.clone(),
            tile_jpeg.clone(),
            item_id.clone(),
            source_id.clone(),
        );
        let server = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let req = read_request(&mut s).await;
                if req.target.contains("Fields=Trickplay") {
                    let body = format!(
                        r#"{{"Id":"{item_srv}","Trickplay":{{"{source_srv}":{{"320":{{"Width":320,"Height":180,"Interval":10000,"TileWidth":10,"TileHeight":10,"TileCount":10,"ThumbnailCount":1000}}}}}}}}"#
                    );
                    respond(&mut s, &body).await;
                } else if req.target.contains("/Trickplay/") {
                    fetched_srv.lock().unwrap().push(req.target);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        jpeg_srv.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&jpeg_srv).await;
                } else {
                    respond_empty(&mut s).await;
                }
            }
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session.clone());
        let scope = crate::ui::cache::CacheScope::from_session(&session).unwrap();
        let cached: Vec<_> = ["0", "1"]
            .into_iter()
            .map(|t| scope.path("trickplay", &[&item_id, &source_id, "320", t], "jpg"))
            .collect();
        cached.iter().for_each(|p| {
            let _ = std::fs::remove_file(p);
        });

        let mut ep0 = entry(&item_id, None);
        ep0.options.trickplay_pending = true;
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, mut finished_rx) = watch::channel(false);
        let handle = tokio::spawn(report_loop(ReportContext {
            api: api.clone(),
            session,
            generation: api.generation(),
            entries: HashMap::from([(0, ep0), (1, entry("ep-other", None))]),
            initial_entry_id: 0,
            deferred: None,
            rx: ev_rx,
            ipc_commands: cmd_tx,
            resources: PlaybackResources::new(
                std::env::temp_dir().join("nonexistent-tp-lazy.sock"),
                Vec::new(),
                None,
                None,
            ),
            trickplay_buffers: create_trickplay_buffers().unwrap(),
            shutdown_rx,
            finished_tx: Some(finished_tx),
        }));

        async fn recv_tp(rx: &mut mpsc::Receiver<ipc::MpvCommand>) -> Vec<String> {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                ipc::MpvCommand::ScriptMessageTo { target, args } => {
                    assert_eq!(target, "thumbfast");
                    args
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }

        // Startup emits lazy trickplay-info with 0 trickplay tile bytes fetched.
        assert_eq!(
            recv_tp(&mut cmd_rx).await,
            vec![
                "jellyfin-trickplay-info",
                "10000",
                "320",
                "180",
                "1000",
                "100"
            ]
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(fetched_tiles.lock().unwrap().is_empty());

        // First hover fetches ONLY tile 0 (1 RTT) -> 100-frame window on @fd0.
        ev_tx
            .send(ipc::MpvEvent::TrickplayNeed(450.0))
            .await
            .unwrap();
        let w1 = recv_tp(&mut cmd_rx).await;
        assert_eq!(
            (w1[0].as_str(), w1[1].as_str(), w1[6].as_str()),
            ("jellyfin-trickplay-window", "100", "0")
        );
        assert_eq!(fetched_tiles.lock().unwrap().len(), 1);
        assert!(fetched_tiles.lock().unwrap()[0].contains("/Trickplay/320/0.jpg"));
        let fd0: i32 = w1[5].trim_start_matches('@').parse().unwrap();

        // Acking @fd0 triggers async neighbor prefetch of ONLY tile 1 -> 200-frame window on @fd1.
        ev_tx
            .send(ipc::MpvEvent::TrickplayReady(fd0))
            .await
            .unwrap();
        let w2 = recv_tp(&mut cmd_rx).await;
        let fd1: i32 = w2[5].trim_start_matches('@').parse().unwrap();
        assert!(
            fd0 != fd1 && (w2[1].as_str(), w2[8].as_str(), w2[9].as_str()) == ("200", "0", "174")
        );
        assert_eq!(fetched_tiles.lock().unwrap().len(), 2);
        assert!(fetched_tiles.lock().unwrap()[1].contains("/Trickplay/320/1.jpg"));
        ev_tx
            .send(ipc::MpvEvent::TrickplayReady(fd1))
            .await
            .unwrap();

        // Switching episodes and returning reuses preserved TrickplayTileCache with 0 new fetches.
        ev_tx.send(ipc::MpvEvent::Loaded(1)).await.unwrap();
        assert_eq!(recv_tp(&mut cmd_rx).await, vec!["jellyfin-trickplay-clear"]);
        ev_tx.send(ipc::MpvEvent::Loaded(0)).await.unwrap();
        assert_eq!(recv_tp(&mut cmd_rx).await, vec!["jellyfin-trickplay-clear"]);
        assert_eq!(recv_tp(&mut cmd_rx).await[0], "jellyfin-trickplay-info");
        ev_tx
            .send(ipc::MpvEvent::TrickplayNeed(450.0))
            .await
            .unwrap();
        assert_eq!(recv_tp(&mut cmd_rx).await[0], "jellyfin-trickplay-window");
        assert_eq!(fetched_tiles.lock().unwrap().len(), 2);

        ev_tx.send(ipc::MpvEvent::Closed).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), finished_rx.wait_for(|d| *d))
            .await
            .unwrap()
            .unwrap();
        handle.await.unwrap();
        server.abort();
        cached.iter().for_each(|p| {
            let _ = std::fs::remove_file(p);
        });
    }
}
