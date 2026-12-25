use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::api::{models::BaseItemDto, Api, Session};

use super::ipc;
use super::negotiate::{
    build_ipc_config, prepare_playlist_entry_with, select_trickplay, sort_episodes_around,
    DeferredEpisodeQueue, PlayOptions, PlaylistEntry,
};
use super::process::{write_dynamic_playlist_file, PlaybackResources};
use super::trickplay::{
    fetch_trickplay_window, send_trickplay_clear, send_trickplay_info, trickplay_geometry,
    window_plan, TrickplayBuffers, TrickplayFetchRequest, TrickplayTarget, TrickplayTileCache,
    TrickplayWindow, TrickplayWindowPlan,
};

const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(10);
const POSITION_QUERY_TIMEOUT: Duration = Duration::from_millis(250);
const SHUTDOWN_POSITION_QUERY_TIMEOUT: Duration = Duration::from_millis(150);
const HTTP_REPORT_TIMEOUT: Duration = Duration::from_secs(5);
const STOPPED_REPORT_TIMEOUT: Duration = Duration::from_millis(1200);
const GRACEFUL_QUIT_TIMEOUT: Duration = Duration::from_millis(1500);
const IPC_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_DEFERRED_FAILURES: usize = 3;

pub struct ActiveSessionGuard {
    counter: Option<Arc<AtomicUsize>>,
}

impl ActiveSessionGuard {
    pub fn enter(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self {
            counter: Some(counter),
        }
    }
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        if let Some(counter) = self.counter.take() {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

pub struct ReportContext {
    pub api: Api,
    pub session: Session,
    pub generation: u64,
    pub entries: HashMap<usize, PlaylistEntry>,
    pub initial_entry_id: usize,
    pub deferred: Option<DeferredEpisodeQueue>,
    pub rx: mpsc::Receiver<ipc::MpvEvent>,
    pub position: ipc::SharedPosition,
    pub ipc_commands: mpsc::Sender<ipc::MpvCommand>,
    pub resources: PlaybackResources,
    pub trickplay_buffers: Option<TrickplayBuffers>,
    pub shutdown_rx: oneshot::Receiver<()>,
    pub finished_tx: Option<watch::Sender<bool>>,
    pub active_session: Option<ActiveSessionGuard>,
}

fn seconds_to_ticks(seconds: f64) -> i64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        0
    } else {
        (seconds * 10_000_000.0) as i64
    }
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
    generation: u64,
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
            generation: 0,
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
        buffers: Option<&TrickplayBuffers>,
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
        self.generation = self.generation.wrapping_add(1);
        self.in_flight_plan = Some((plan.first, plan.count));
        let memfd_target = buffers.map(TrickplayBuffers::prepare_target);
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
            memfd_target,
            generation: self.generation,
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
        self.start_plan(
            ctx,
            opts,
            window_plan(geom, seconds, covered),
            debounce,
            ctx.trickplay_buffers.as_ref(),
        );
    }
}

#[derive(Clone, Copy)]
enum BatchDirection {
    Append,
    Prepend,
}

struct DeferredBatch {
    direction: BatchDirection,
    entry_id: usize,
    entry: PlaylistEntry,
    playlist_file: PathBuf,
}

type PendingProgress = (oneshot::Receiver<Option<f64>>, tokio::time::Instant);

async fn await_pending_progress(pending: &mut Option<PendingProgress>) -> Option<f64> {
    let Some((reply, deadline)) = pending.as_mut() else {
        return std::future::pending().await;
    };
    tokio::select! {
        res = reply => res.ok().flatten(),
        _ = tokio::time::sleep_until(*deadline) => None,
    }
}

async fn recv_deferred_batch(
    rx: &mut Option<mpsc::Receiver<DeferredBatch>>,
) -> Option<DeferredBatch> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Contiguous sliding window around the active episode so `mpv` `append` /
/// `insert-at 0` preserve exact order without negotiating the whole series upfront.
struct SlidingEpisodeWindow {
    items: Vec<Option<BaseItemDto>>,
    ids: Vec<usize>,
    current: usize,
    before: usize,
    after: usize,
    before_ready: usize,
    after_ready: usize,
    before_failures: usize,
    after_failures: usize,
}

impl SlidingEpisodeWindow {
    fn new(episodes: Vec<BaseItemDto>, start_pos: usize, start_entry_id: usize) -> Self {
        let ids = (0..episodes.len())
            .map(|i| {
                if i == start_pos {
                    start_entry_id
                } else {
                    i + usize::from(i >= start_entry_id)
                }
            })
            .collect();
        let items = episodes
            .into_iter()
            .enumerate()
            .map(|(i, ep)| (i != start_pos).then_some(ep))
            .collect();
        Self {
            items,
            ids,
            current: start_pos,
            before: start_pos,
            after: start_pos + 1,
            before_ready: start_pos,
            after_ready: start_pos,
            before_failures: 0,
            after_failures: 0,
        }
    }

    fn set_active(&mut self, entry_id: usize) {
        if let Some(idx) = self.ids.iter().position(|&id| id == entry_id) {
            if idx != self.current {
                self.current = idx;
                self.before_failures = 0;
                self.after_failures = 0;
            }
        }
    }

    fn is_exhausted(&self) -> bool {
        self.before == 0 && self.after >= self.items.len()
    }

    fn mark_attached(&mut self, direction: BatchDirection, idx: usize) {
        match direction {
            BatchDirection::Append => {
                self.after_ready = self.after_ready.max(idx);
                self.after_failures = 0;
            }
            BatchDirection::Prepend => {
                self.before_ready = self.before_ready.min(idx);
                self.before_failures = 0;
            }
        }
    }

    fn mark_failed(&mut self, direction: BatchDirection) {
        match direction {
            BatchDirection::Append => self.after_failures += 1,
            BatchDirection::Prepend => self.before_failures += 1,
        }
    }

    fn next(&mut self) -> Option<(BatchDirection, usize, usize, BaseItemDto)> {
        if self.after_ready <= self.current
            && self.after_failures < MAX_DEFERRED_FAILURES
            && self.after < self.items.len()
        {
            let i = self.after;
            self.after += 1;
            if let Some(ep) = self.items[i].take() {
                return Some((BatchDirection::Append, i, self.ids[i], ep));
            }
        }
        if self.before_ready >= self.current
            && self.before_failures < MAX_DEFERRED_FAILURES
            && self.before > 0
        {
            self.before -= 1;
            let i = self.before;
            if let Some(ep) = self.items[i].take() {
                return Some((BatchDirection::Prepend, i, self.ids[i], ep));
            }
        }
        None
    }
}

fn spawn_deferred_episode_loader(
    api: Api,
    session: Session,
    generation: u64,
    start_entry_id: usize,
    deferred: DeferredEpisodeQueue,
    mut active_entry_rx: watch::Receiver<usize>,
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
        let episodes = match api
            .episodes_for_playback_with(
                &session,
                generation,
                &deferred.series_id,
                deferred.season_id.as_deref(),
            )
            .await
        {
            Ok(episodes) => episodes,
            Err(err) => {
                eprintln!("deferred episode list lookup failed: {err:#}");
                return;
            }
        };
        if api.generation() != generation || tx.is_closed() {
            return;
        }
        let (sorted, start_pos) =
            sort_episodes_around(episodes, deferred.start_item, deferred.play_whole_series);
        let mut window = SlidingEpisodeWindow::new(sorted, start_pos, start_entry_id);
        let mut seq = 0usize;

        loop {
            if api.generation() != generation || tx.is_closed() {
                break;
            }
            window.set_active(*active_entry_rx.borrow_and_update());

            if let Some((direction, idx, entry_id, item)) = window.next() {
                let entry = match prepare_playlist_entry_with(
                    &api,
                    &session,
                    generation,
                    item,
                    &deferred.tracks,
                    None,
                    false,
                )
                .await
                {
                    Ok(entry) => entry,
                    Err(err) => {
                        eprintln!("deferred episode negotiation failed: {err:#}");
                        window.mark_failed(direction);
                        continue;
                    }
                };
                if api.generation() != generation || tx.is_closed() {
                    break;
                }
                seq += 1;
                let label = match direction {
                    BatchDirection::Append => "after",
                    BatchDirection::Prepend => "before",
                };
                let plain = entry.clone();
                let dir = runtime_dir.clone();
                let playlist_file = match tokio::task::spawn_blocking(move || {
                    write_dynamic_playlist_file(
                        &dir,
                        unique,
                        seq,
                        label,
                        std::slice::from_ref(&plain),
                    )
                })
                .await
                {
                    Ok(Ok(path)) => path,
                    Ok(Err(err)) => {
                        eprintln!("failed writing deferred playlist batch: {err:#}");
                        window.mark_failed(direction);
                        continue;
                    }
                    Err(_) => break,
                };
                if tx
                    .send(DeferredBatch {
                        direction,
                        entry_id,
                        entry,
                        playlist_file: playlist_file.clone(),
                    })
                    .await
                    .is_err()
                {
                    let _ = std::fs::remove_file(&playlist_file);
                    break;
                }
                window.mark_attached(direction, idx);
                continue;
            }

            if window.is_exhausted() {
                break;
            }
            tokio::select! {
                _ = tx.closed() => break,
                changed = active_entry_rx.changed() => if changed.is_err() { break; }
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
    let mut played_ids = vec![opts.item_id.clone()];
    let mut media_source_id = initial_entry.decision.media_source.id.clone();
    if let Some(ticks) = initial_resume_ticks {
        if ctx.position.load() == 0.0 {
            ctx.position.store(ticks as f64 / 10_000_000.0);
        }
    }
    let initial_position = ctx.position.load();
    let mut paused = false;
    let mut next_report = tokio::time::Instant::now() + PROGRESS_REPORT_INTERVAL;
    let mut pending_progress: Option<PendingProgress> = None;

    let (active_entry_tx, mut deferred_rx, mut deferred_task) = match ctx.deferred.take() {
        Some(deferred) => {
            let (entry_tx, entry_rx) = watch::channel(ctx.initial_entry_id);
            let (rx, task) = spawn_deferred_episode_loader(
                ctx.api.clone(),
                ctx.session.clone(),
                ctx.generation,
                ctx.initial_entry_id,
                deferred,
                entry_rx,
                ctx.resources.runtime_dir(),
            );
            (Some(entry_tx), Some(rx), Some(task))
        }
        None => (None, None, None),
    };

    reporter.send_nonblocking(
        ReportKind::Playing,
        session_payload(
            &opts,
            media_source_id.as_deref(),
            seconds_to_ticks(initial_position),
            false,
            true,
        ),
    );

    let mut trickplay = TrickplayController::new();
    trickplay.publish_metadata_or_fetch(&ctx, &opts).await;

    loop {
        tokio::select! {
            _ = &mut ctx.shutdown_rx => {
                handle_shutdown_grace(&mut ctx, active, &mut paused).await;
                break;
            }
            _ = wait_for_child_exit(&mut ctx.resources.child) => {
                ctx.resources.clear_child();
                drain_ipc_until_closed(&mut ctx, &mut paused).await;
                break;
            }
            batch = recv_deferred_batch(&mut deferred_rx), if deferred_rx.is_some() => {
                match batch {
                    Some(batch) => {
                        let is_before = matches!(batch.direction, BatchDirection::Prepend);
                        ctx.resources
                            .track_playlist_file(batch.playlist_file.clone(), is_before);
                        let playlist_file = batch.playlist_file.to_string_lossy().into_owned();
                        let ipc_entries =
                            vec![(batch.entry_id, build_ipc_config(&batch.entry, false))];
                        ctx.entries.insert(batch.entry_id, batch.entry);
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
                    ipc::MpvEvent::Pause(p) => paused = p,
                    ipc::MpvEvent::TrickplayNeed(seconds) => {
                        if active && ctx.trickplay_buffers.is_some() {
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
                                    ctx.trickplay_buffers.as_ref(),
                                );
                            }
                        }
                    }
                    ipc::MpvEvent::Loaded(entry_id) => {
                        pending_progress = None;
                        let Some(entry) = ctx.entries.get_mut(&entry_id) else {
                            continue;
                        };
                        let was_active = active;
                        if was_active {
                            reporter.send_nonblocking(
                                ReportKind::Stopped,
                                session_payload(
                                    &opts,
                                    media_source_id.as_deref(),
                                    seconds_to_ticks(ctx.position.load()),
                                    paused,
                                    false,
                                ),
                            );
                        }
                        trickplay.reset_for_episode(ctx.trickplay_buffers.as_mut());
                        if ctx.trickplay_buffers.is_some() {
                            send_trickplay_clear(&ctx.ipc_commands).await;
                        }
                        if let Some(tx) = &active_entry_tx {
                            let _ = tx.send(entry_id);
                        }
                        active = true;
                        let resume_ticks = entry.options.resume_ticks.take();
                        opts = entry.options.clone();
                        if !played_ids.contains(&opts.item_id) {
                            played_ids.push(opts.item_id.clone());
                        }
                        media_source_id = entry.decision.media_source.id.clone();
                        let start_secs = resume_ticks.unwrap_or(0) as f64 / 10_000_000.0;
                        if was_active {
                            ctx.position.store(start_secs);
                        }
                        paused = false;
                        trickplay.publish_metadata_or_fetch(&ctx, &opts).await;
                        reporter.send_nonblocking(
                            ReportKind::Playing,
                            session_payload(
                                &opts,
                                media_source_id.as_deref(),
                                resume_ticks.unwrap_or(0),
                                false,
                                true,
                            ),
                        );
                        next_report = tokio::time::Instant::now() + PROGRESS_REPORT_INTERVAL;
                    }
                    ipc::MpvEvent::Ended(ended_pos) => {
                        pending_progress = None;
                        if active {
                            let secs = ended_pos.unwrap_or_else(|| ctx.position.load());
                            reporter.send_nonblocking(
                                ReportKind::Stopped,
                                session_payload(
                                    &opts,
                                    media_source_id.as_deref(),
                                    seconds_to_ticks(secs),
                                    paused,
                                    false,
                                ),
                            );
                            active = false;
                        }
                        trickplay.reset_for_episode(ctx.trickplay_buffers.as_mut());
                    }
                    ipc::MpvEvent::Error(reason) => {
                        pending_progress = None;
                        eprintln!("mpv playback error: {reason}");
                        if active {
                            reporter.send_nonblocking(
                                ReportKind::Stopped,
                                session_payload(
                                    &opts,
                                    media_source_id.as_deref(),
                                    seconds_to_ticks(ctx.position.load()),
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
            pos_result = await_pending_progress(&mut pending_progress), if pending_progress.is_some() => {
                pending_progress = None;
                if active {
                    let secs = pos_result.unwrap_or_else(|| ctx.position.load());
                    reporter.send_nonblocking(
                        ReportKind::Progress,
                        session_payload(
                            &opts,
                            media_source_id.as_deref(),
                            seconds_to_ticks(secs),
                            paused,
                            false,
                        ),
                    );
                }
            }
            _ = tokio::time::sleep_until(next_report) => {
                next_report = tokio::time::Instant::now() + PROGRESS_REPORT_INTERVAL;
                if active && pending_progress.is_none() {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    if ctx
                        .ipc_commands
                        .try_send(ipc::MpvCommand::QueryPosition { reply: reply_tx })
                        .is_ok()
                    {
                        pending_progress =
                            Some((reply_rx, tokio::time::Instant::now() + POSITION_QUERY_TIMEOUT));
                    } else {
                        reporter.send_nonblocking(
                            ReportKind::Progress,
                            session_payload(
                                &opts,
                                media_source_id.as_deref(),
                                seconds_to_ticks(ctx.position.load()),
                                paused,
                                false,
                            ),
                        );
                    }
                }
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

    drop(active_entry_tx);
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
            seconds_to_ticks(ctx.position.load()),
            paused,
            false,
        )
    });
    reporter.finish(final_stopped).await;
    // Release active-playback status before emitting ContentChanged so the UI
    // treats the post-playback refresh as ready to run immediately.
    drop(ctx.active_session.take());
    ctx.api
        .emit_content_changed_for_items_if_current(ctx.generation, played_ids);

    drop(ctx.trickplay_buffers);
    drop(ctx.resources);
    if let Some(tx) = ctx.finished_tx {
        let _ = tx.send(true);
    }
}

async fn handle_shutdown_grace(ctx: &mut ReportContext, active: bool, paused: &mut bool) {
    if active {
        let (reply_tx, reply_rx) = oneshot::channel();
        if ctx
            .ipc_commands
            .try_send(ipc::MpvCommand::QueryPosition { reply: reply_tx })
            .is_ok()
        {
            if let Ok(Ok(Some(secs))) =
                tokio::time::timeout(SHUTDOWN_POSITION_QUERY_TIMEOUT, reply_rx).await
            {
                ctx.position.store(secs);
            }
        }
    }

    let _ = tokio::time::timeout(
        Duration::from_millis(200),
        ctx.ipc_commands.send(ipc::MpvCommand::Quit),
    )
    .await;

    let mut file_ended = !active;
    let deadline = tokio::time::Instant::now() + GRACEFUL_QUIT_TIMEOUT;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = wait_for_child_exit(&mut ctx.resources.child) => {
                ctx.resources.clear_child();
                drain_ipc_until_closed(ctx, paused).await;
                break;
            }
            ev = ctx.rx.recv() => {
                match ev {
                    Some(ipc::MpvEvent::Closed) | None => break,
                    Some(other) => {
                        if apply_tail_event(other, &ctx.position, paused) {
                            file_ended = true;
                        }
                        if file_ended && ctx.resources.child.is_none() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn drain_ipc_until_closed(ctx: &mut ReportContext, paused: &mut bool) {
    let deadline = tokio::time::Instant::now() + IPC_EXIT_DRAIN_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, ctx.rx.recv()).await {
            Ok(Some(ipc::MpvEvent::Closed)) | Ok(None) | Err(_) => break,
            Ok(Some(ev)) => {
                let _ = apply_tail_event(ev, &ctx.position, paused);
            }
        }
    }
}

fn apply_tail_event(ev: ipc::MpvEvent, position: &ipc::SharedPosition, paused: &mut bool) -> bool {
    match ev {
        ipc::MpvEvent::Pause(p) => {
            *paused = p;
            false
        }
        ipc::MpvEvent::Ended(ended_pos) => {
            if let Some(secs) = ended_pos {
                position.store(secs);
            }
            true
        }
        ipc::MpvEvent::Error(_) => true,
        _ => false,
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

    async fn respond_json(socket: &mut TcpStream, body: &str) {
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
        let position = ipc::SharedPosition::default();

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
            position: position.clone(),
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers,
            shutdown_rx,
            finished_tx: Some(finished_tx),
            active_session: None,
        }));

        // Verify Ended(Some(12.5)) preserves ep1's stop position even when
        // SharedPosition is overwritten for ep2 before report_loop processes it.
        ev_tx.send(ipc::MpvEvent::Ended(Some(12.5))).await.unwrap();
        position.store(0.0);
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

        let _ = shutdown_tx.send(());

        // Shutdown grace queries final position before sending Quit.
        match tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            ipc::MpvCommand::QueryPosition { reply } => {
                let _ = reply.send(Some(3.0));
            }
            other => panic!("expected QueryPosition before Quit, got {other:?}"),
        }

        let quit_cmd = tokio::time::timeout(Duration::from_secs(2), cmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(quit_cmd, ipc::MpvCommand::Quit));
        ev_tx.send(ipc::MpvEvent::Ended(None)).await.unwrap();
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
            Ok(ApiEvent::ContentChanged { .. })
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
            position: ipc::SharedPosition::default(),
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers: None,
            shutdown_rx,
            finished_tx: Some(finished_tx),
            active_session: None,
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
        let position = ipc::SharedPosition::default();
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
            position: position.clone(),
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers,
            shutdown_rx,
            finished_tx: Some(finished_tx),
            active_session: None,
        }));

        // Even with /Sessions/Playing hung, IPC events & transitions process immediately.
        position.store(5.0);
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

    #[tokio::test]
    async fn report_loop_50_episode_series_sliding_window_advances_on_loaded_and_cleans_up() {
        use crate::playback::negotiate::{prepare_item_playback, PlaybackRequest};
        use std::sync::Mutex;

        async fn recv_ep(
            rx: &mut mpsc::Receiver<ipc::MpvCommand>,
            append: bool,
            ep: &str,
        ) -> (usize, PathBuf) {
            match tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                ipc::MpvCommand::AppendPlaylist {
                    entries,
                    playlist_file,
                } if append => {
                    assert!(entries[0].1.url.contains(&format!("/Videos/{ep}/")));
                    (entries[0].0, PathBuf::from(playlist_file))
                }
                ipc::MpvCommand::PrependPlaylist {
                    entries,
                    playlist_file,
                } if !append => {
                    assert!(entries[0].1.url.contains(&format!("/Videos/{ep}/")));
                    (entries[0].0, PathBuf::from(playlist_file))
                }
                other => panic!("unexpected command for {ep}: {other:?}"),
            }
        }

        let negotiated: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let negotiated_srv = negotiated.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());

        let episodes_json = json!({
            "Items": (1..=50).rev().map(|n| json!({
                "Id": format!("ep-{n}"), "Name": format!("Episode {n}"), "Type": "Episode",
                "SeriesId": "series-50", "SeasonId": if n <= 25 { "s1" } else { "s2" },
                "ParentIndexNumber": if n <= 25 { 1 } else { 2 },
                "IndexNumber": if n <= 25 { n } else { n - 25 },
            })).collect::<Vec<_>>()
        })
        .to_string();

        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (line, _) = read_http_request(&mut socket).await;
                if line.starts_with("GET /Users/user-a/Items?") {
                    respond_json(&mut socket, &episodes_json).await;
                } else if let Some(id) = line
                    .strip_prefix("POST /Items/")
                    .filter(|r| r.contains("/PlaybackInfo"))
                    .and_then(|r| r.split('/').next())
                {
                    negotiated_srv.lock().unwrap().push(id.to_string());
                    if id == "ep-12" {
                        socket
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await
                            .unwrap();
                    } else {
                        let resp = format!(
                            r#"{{"PlaySessionId":"s-{id}","MediaSources":[{{"Id":"src-{id}","SupportsDirectPlay":true}}]}}"#
                        );
                        respond_json(&mut socket, &resp).await;
                    }
                } else {
                    respond_empty(&mut socket).await;
                }
            }
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session.clone());
        let generation = api.generation();

        let ep10 = BaseItemDto {
            id: Some("ep-10".into()),
            name: Some("Ten".into()),
            type_field: Some("Episode".into()),
            series_id: Some("series-50".into()),
            season_id: Some("s1".into()),
            parent_index_number: Some(1),
            index_number: Some(10),
            ..Default::default()
        };
        let prepared = prepare_item_playback(
            &api,
            PlaybackRequest {
                item_id: "ep-10".into(),
                item: Some(ep10),
                item_has_detail_fields: true,
                play_whole_series: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(*negotiated.lock().unwrap(), ["ep-10"]);

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("plenka-win50-{unique}"));
        crate::playback::process::create_private_dir(&dir).unwrap();
        let resources =
            PlaybackResources::new(dir.join("mpv.sock"), Vec::new(), None, Some(dir.clone()));

        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, mut finished_rx) = watch::channel(false);
        let start_id = prepared.start_entry_id;
        let entries = HashMap::from([(start_id, prepared.entries.into_iter().next().unwrap())]);

        let handle = tokio::spawn(report_loop(ReportContext {
            api,
            session,
            generation,
            entries,
            initial_entry_id: start_id,
            deferred: prepared.deferred,
            rx: ev_rx,
            position: ipc::SharedPosition::default(),
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers: None,
            shutdown_rx,
            finished_tx: Some(finished_tx),
            active_session: None,
        }));

        let (ep11_id, f11) = recv_ep(&mut cmd_rx, true, "ep-11").await;
        let (ep9_id, f9) = recv_ep(&mut cmd_rx, false, "ep-9").await;
        assert!(
            tokio::time::timeout(Duration::from_millis(120), cmd_rx.recv())
                .await
                .is_err()
        );
        assert_eq!(*negotiated.lock().unwrap(), ["ep-10", "ep-11", "ep-9"]);

        ev_tx.send(ipc::MpvEvent::Loaded(ep11_id)).await.unwrap();
        let (_, f13) = recv_ep(&mut cmd_rx, true, "ep-13").await;
        ev_tx.send(ipc::MpvEvent::Loaded(ep9_id)).await.unwrap();
        let (_, f8) = recv_ep(&mut cmd_rx, false, "ep-8").await;
        assert_eq!(
            *negotiated.lock().unwrap(),
            ["ep-10", "ep-11", "ep-9", "ep-12", "ep-13", "ep-8"]
        );

        ev_tx.send(ipc::MpvEvent::Closed).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), finished_rx.wait_for(|done| *done))
            .await
            .unwrap()
            .unwrap();
        handle.await.unwrap();
        server.abort();
        for path in [f11, f9, f13, f8] {
            assert!(!path.exists());
        }
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn report_loop_drains_ipc_after_child_exit_before_final_stopped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let reports = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                respond_empty(&mut socket).await;
                seen.push(req);
            }
            seen
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session.clone());
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let mut resources = PlaybackResources::new(
            std::env::temp_dir().join("nonexistent-child-exit-race.sock"),
            Vec::new(),
            None,
            None,
        );
        resources.set_child(
            tokio::process::Command::new("sh")
                .args(["-c", "exit 0"])
                .spawn()
                .unwrap(),
        );

        let handle = tokio::spawn(report_loop(ReportContext {
            api: api.clone(),
            session,
            generation: api.generation(),
            entries: HashMap::from([(0, entry("ep1", None))]),
            initial_entry_id: 0,
            deferred: None,
            rx: ev_rx,
            position: ipc::SharedPosition::default(),
            ipc_commands: cmd_tx,
            resources,
            trickplay_buffers: None,
            shutdown_rx,
            finished_tx: None,
            active_session: None,
        }));

        // Child exits immediately, before IPC delivers the frozen final position.
        tokio::time::sleep(Duration::from_millis(30)).await;
        ev_tx.send(ipc::MpvEvent::Ended(Some(42.0))).await.unwrap();
        ev_tx.send(ipc::MpvEvent::Closed).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .unwrap()
            .unwrap();

        let seen = reports.await.unwrap();
        assert!(seen[1].0.starts_with("POST /Sessions/Playing/Stopped "));
        assert_eq!(seen[1].1["PositionTicks"], 420_000_000);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn report_loop_lazy_trickplay_zero_startup_single_tile_hover_and_cache_reuse() {
        use crate::api::session_contract_tests::{read_request, respond};
        use std::sync::Mutex;

        // 4x4 grayscale JPEG matching the test manifest below (zero gdk-pixbuf).
        const GRAY_4X4_JPEG: &[u8] = &[
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00,
            0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x04, 0x00, 0x04,
            0x01, 0x01, 0x11, 0x00, 0xff, 0xc4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xc4,
            0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00,
            0x3f, 0x00, 0x7f, 0xff, 0xd9,
        ];
        let tile_jpeg = Arc::new(GRAY_4X4_JPEG.to_vec());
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
                        r#"{{"Id":"{item_srv}","Trickplay":{{"{source_srv}":{{"320":{{"Width":2,"Height":2,"Interval":10000,"TileWidth":2,"TileHeight":2,"TileCount":10,"ThumbnailCount":40}}}}}}}}"#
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
            position: ipc::SharedPosition::default(),
            resources: PlaybackResources::new(
                std::env::temp_dir().join("nonexistent-tp-lazy.sock"),
                Vec::new(),
                None,
                None,
            ),
            trickplay_buffers: create_trickplay_buffers().unwrap(),
            shutdown_rx,
            finished_tx: Some(finished_tx),
            active_session: None,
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
            vec!["jellyfin-trickplay-info", "10000", "2", "2", "40", "4"]
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(fetched_tiles.lock().unwrap().is_empty());

        // First hover fetches ONLY the hovered tile (1 RTT) -> 4-frame window on @fd0.
        ev_tx
            .send(ipc::MpvEvent::TrickplayNeed(15.0))
            .await
            .unwrap();
        let w1 = recv_tp(&mut cmd_rx).await;
        assert_eq!(
            (w1[0].as_str(), w1[1].as_str(), w1[6].as_str()),
            ("jellyfin-trickplay-window", "4", "0")
        );
        assert_eq!(fetched_tiles.lock().unwrap().len(), 1);
        assert!(fetched_tiles.lock().unwrap()[0].contains("/Trickplay/2/0.jpg"));
        let fd0: i32 = w1[5].trim_start_matches('@').parse().unwrap();

        // Acking @fd0 triggers async neighbor prefetch of ONLY tile 1 -> 8-frame window on @fd1.
        ev_tx
            .send(ipc::MpvEvent::TrickplayReady(fd0))
            .await
            .unwrap();
        let w2 = recv_tp(&mut cmd_rx).await;
        let fd1: i32 = w2[5].trim_start_matches('@').parse().unwrap();
        assert!(fd0 != fd1);
        assert_eq!(w2[1].as_str(), "12");
        assert_eq!(w2[8].as_str(), "0");
        assert_eq!(fetched_tiles.lock().unwrap().len(), 3);
        assert!(fetched_tiles.lock().unwrap()[1].contains("/Trickplay/2/1.jpg"));
        assert!(fetched_tiles.lock().unwrap()[2].contains("/Trickplay/2/2.jpg"));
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
            .send(ipc::MpvEvent::TrickplayNeed(15.0))
            .await
            .unwrap();
        assert_eq!(recv_tp(&mut cmd_rx).await[0], "jellyfin-trickplay-window");
        assert_eq!(fetched_tiles.lock().unwrap().len(), 3);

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
