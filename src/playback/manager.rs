use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch, Mutex};

use crate::api::{Api, Session};

use super::ipc;
use super::negotiate::{
    build_ipc_config, PlayOptions, PlaylistEntry, PreparedPlayback, StreamDecision,
};
use super::process::{
    mpv_arguments, prepare_runtime_artifacts_with_trickplay, spawn_mpv, wait_for_socket,
    PlaybackResources,
};
use super::report::{report_loop, ActiveSessionGuard, ReportContext};
use super::trickplay::TrickplayBuffers;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Default)]
struct StartupState {
    generation: u64,
    cancel_tx: Option<watch::Sender<bool>>,
}

struct ActivePlayback {
    shutdown_tx: Option<oneshot::Sender<()>>,
    finished_rx: watch::Receiver<bool>,
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|value| *value).await;
}

impl ActivePlayback {
    async fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(STOP_TIMEOUT, wait_watch_true(&mut self.finished_rx)).await;
    }
}

#[derive(Default)]
struct ManagerState {
    active: Option<ActivePlayback>,
}

pub(crate) struct LaunchedMpv {
    pub stream: UnixStream,
    pub resources: PlaybackResources,
    pub trickplay_buffers: Option<TrickplayBuffers>,
}

/// Application-level playback coordinator enforcing at most one active mpv
/// session at a time.
#[derive(Clone)]
pub struct PlaybackManager {
    inner: Arc<Mutex<ManagerState>>,
    startup: Arc<std::sync::Mutex<StartupState>>,
    active_sessions: Arc<AtomicUsize>,
}

impl Default for PlaybackManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ManagerState::default())),
            startup: Arc::new(std::sync::Mutex::new(StartupState::default())),
            active_sessions: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Non-blocking check for whether an `mpv` playback session is currently
    /// running (used on the GTK main thread to suppress background refresh
    /// storms during active playback).
    pub fn is_active_sync(&self) -> bool {
        self.active_sessions.load(Ordering::Acquire) > 0
    }

    /// Spawn mpv for a single item, replacing any active playback.
    pub async fn play(&self, api: &Api, decision: StreamDecision, opts: PlayOptions) -> Result<()> {
        self.play_prepared(
            api,
            PreparedPlayback {
                entries: vec![PlaylistEntry {
                    decision,
                    options: opts,
                }],
                start_index: 0,
                start_entry_id: 0,
                deferred: None,
            },
        )
        .await
    }

    /// Spawn mpv for a prepared playback (single item or episode queue with
    /// lazy background negotiation), replacing any active playback first.
    pub async fn play_prepared(&self, api: &Api, prepared: PreparedPlayback) -> Result<()> {
        let (session, generation) = api.snapshot_with_generation();
        self.play_prepared_with(api, session, generation, prepared)
            .await
    }

    /// Session-pinned variant of [`Self::play_prepared`], aborting launch cleanly
    /// if `api.generation()` has moved past `generation`.
    pub async fn play_prepared_with(
        &self,
        api: &Api,
        session: Session,
        generation: u64,
        prepared: PreparedPlayback,
    ) -> Result<()> {
        let force_trickplay = prepared.has_any_trickplay();
        self.play_prepared_with_session_and_launcher(
            api,
            session,
            generation,
            prepared,
            move |entries, start_index, session| {
                launch_mpv(entries, start_index, session, force_trickplay)
            },
        )
        .await
    }

    /// Spawn mpv for an ordered playlist starting at `start_index`, replacing
    /// any active playback first.
    pub async fn play_playlist(
        &self,
        api: &Api,
        entries: Vec<PlaylistEntry>,
        start_index: usize,
    ) -> Result<()> {
        self.play_prepared(
            api,
            PreparedPlayback {
                entries,
                start_index,
                start_entry_id: start_index,
                deferred: None,
            },
        )
        .await
    }

    /// Stop any in-flight startup or active playback, awaiting `/Sessions/Playing/Stopped`
    /// and child cleanup within a bounded timeout.
    pub async fn stop(&self) {
        {
            let mut startup = self.startup.lock().unwrap();
            startup.generation = startup.generation.wrapping_add(1);
            if let Some(cancel) = startup.cancel_tx.take() {
                let _ = cancel.send(true);
            }
        }
        let mut state = self.inner.lock().await;
        if let Some(active) = state.active.take() {
            active.stop().await;
        }
    }

    /// Returns `true` if a playback session is currently active.
    pub async fn is_active(&self) -> bool {
        let mut state = self.inner.lock().await;
        if let Some(active) = state.active.as_ref() {
            if *active.finished_rx.borrow() {
                state.active = None;
                return false;
            }
            return true;
        }
        false
    }

    fn begin_startup(&self) -> (u64, watch::Receiver<bool>) {
        let mut startup = self.startup.lock().unwrap();
        startup.generation = startup.generation.wrapping_add(1);
        if let Some(prev_cancel) = startup.cancel_tx.take() {
            let _ = prev_cancel.send(true);
        }
        let (tx, rx) = watch::channel(false);
        startup.cancel_tx = Some(tx);
        (startup.generation, rx)
    }

    fn is_startup_current(&self, generation: u64) -> bool {
        self.startup.lock().unwrap().generation == generation
    }

    #[cfg(test)]
    pub(crate) async fn play_playlist_with_launcher<F, Fut>(
        &self,
        api: &Api,
        entries: Vec<PlaylistEntry>,
        start_index: usize,
        launcher: F,
    ) -> Result<()>
    where
        F: FnOnce(Vec<PlaylistEntry>, usize, Session) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<LaunchedMpv>> + Send + 'static,
    {
        let (session, generation) = api.snapshot_with_generation();
        self.play_prepared_with_session_and_launcher(
            api,
            session,
            generation,
            PreparedPlayback {
                entries,
                start_index,
                start_entry_id: start_index,
                deferred: None,
            },
            launcher,
        )
        .await
    }

    pub(crate) async fn play_prepared_with_session_and_launcher<F, Fut>(
        &self,
        api: &Api,
        session: Session,
        generation: u64,
        prepared: PreparedPlayback,
        launcher: F,
    ) -> Result<()>
    where
        F: FnOnce(Vec<PlaylistEntry>, usize, Session) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<LaunchedMpv>> + Send + 'static,
    {
        if prepared.entries.get(prepared.start_index).is_none() {
            return Err(anyhow!("playlist start entry is missing"));
        }
        if api.generation() != generation {
            return Ok(());
        }

        // Run replacement, launch, and cleanup inside a detached Tokio task so
        // cancelling the caller (e.g. `TaskSlot`) cancels startup via
        // `CancelStartupOnDrop` without dropping the mutex mid-shutdown.
        struct CancelStartupOnDrop {
            startup: Arc<std::sync::Mutex<StartupState>>,
            generation: u64,
            armed: bool,
        }
        impl Drop for CancelStartupOnDrop {
            fn drop(&mut self) {
                if self.armed {
                    let mut s = self.startup.lock().unwrap();
                    if s.generation == self.generation {
                        s.generation = s.generation.wrapping_add(1);
                        if let Some(cancel) = s.cancel_tx.take() {
                            let _ = cancel.send(true);
                        }
                    }
                }
            }
        }

        let (startup_gen, cancel_rx) = self.begin_startup();
        let mut cancel_guard = CancelStartupOnDrop {
            startup: self.startup.clone(),
            generation: startup_gen,
            armed: true,
        };
        let handle = tokio::spawn(self.clone().run_prepared_startup(
            api.clone(),
            session,
            generation,
            startup_gen,
            cancel_rx,
            prepared,
            launcher,
        ));
        let res = handle.await.context("playback startup task panicked")?;
        cancel_guard.armed = false;
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_prepared_startup<F, Fut>(
        self,
        api: Api,
        session: Session,
        generation: u64,
        startup_gen: u64,
        mut cancel_rx: watch::Receiver<bool>,
        prepared: PreparedPlayback,
        launcher: F,
    ) -> Result<()>
    where
        F: FnOnce(Vec<PlaylistEntry>, usize, Session) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<LaunchedMpv>> + Send + 'static,
    {
        let PreparedPlayback {
            entries,
            start_index,
            start_entry_id,
            deferred,
        } = prepared;
        let mut guard = self.inner.lock().await;

        if !self.is_startup_current(startup_gen) || api.generation() != generation {
            return Ok(());
        }
        if let Some(prev) = guard.active.take() {
            prev.stop().await;
        }
        if !self.is_startup_current(startup_gen) || api.generation() != generation {
            return Ok(());
        }

        let launched = tokio::select! {
            _ = wait_watch_true(&mut cancel_rx) => return Ok(()),
            res = launcher(entries.clone(), start_index, session.clone()) => res?,
        };

        if !self.is_startup_current(startup_gen) || api.generation() != generation {
            drop(launched);
            return Ok(());
        }

        let LaunchedMpv {
            stream,
            mut resources,
            trickplay_buffers,
        } = launched;

        let (tx, mut rx) = mpsc::channel(64);
        let (ipc_commands, ipc_command_rx) = mpsc::channel(32);
        let initial_position =
            entries[start_index].options.resume_ticks.unwrap_or(0) as f64 / 10_000_000.0;
        let shared_position = ipc::SharedPosition::new(initial_position);
        let initial_ids: Vec<usize> = if entries.len() == 1 {
            vec![start_entry_id]
        } else {
            (0..entries.len()).collect()
        };
        let ipc_playlist: Vec<(usize, ipc::PlaylistConfig)> = initial_ids
            .iter()
            .copied()
            .zip(build_ipc_playlist(&entries))
            .collect();
        let playlist_files = resources
            .playlist_files()
            .iter()
            .map(|(path, before)| (path.to_string_lossy().into_owned(), *before))
            .collect();
        tokio::spawn(ipc::playlist_reader_with_ids(
            stream,
            tx.clone(),
            shared_position.clone(),
            ipc_playlist,
            playlist_files,
            start_index,
            ipc_command_rx,
        ));

        // Do not report playback until mpv confirms that the media loaded.
        let startup = tokio::select! {
            _ = wait_watch_true(&mut cancel_rx) => {
                resources.terminate_and_reap().await;
                drop(trickplay_buffers);
                drop(resources);
                return Ok(());
            }
            res = wait_for_loaded(&mut rx) => res,
        };

        let active_entry_id = match startup {
            Ok(entry_id) => entry_id,
            Err(error) => {
                resources.terminate_and_reap().await;
                drop(trickplay_buffers);
                drop(resources);
                return Err(error);
            }
        };

        if !self.is_startup_current(startup_gen) || api.generation() != generation {
            resources.terminate_and_reap().await;
            drop(trickplay_buffers);
            drop(resources);
            return Ok(());
        }

        let entries_by_id: HashMap<usize, PlaylistEntry> =
            initial_ids.into_iter().zip(entries).collect();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, finished_rx) = watch::channel(false);
        let active_guard = ActiveSessionGuard::enter(self.active_sessions.clone());

        tokio::spawn(report_loop(ReportContext {
            api: api.clone(),
            session,
            generation,
            entries: entries_by_id,
            initial_entry_id: active_entry_id,
            deferred,
            rx,
            position: shared_position,
            ipc_commands,
            resources,
            trickplay_buffers,
            shutdown_rx,
            finished_tx: Some(finished_tx),
            active_session: Some(active_guard),
        }));

        guard.active = Some(ActivePlayback {
            shutdown_tx: Some(shutdown_tx),
            finished_rx,
        });
        Ok(())
    }
}

async fn launch_mpv(
    entries: Vec<PlaylistEntry>,
    start_index: usize,
    session: Session,
    force_trickplay: bool,
) -> Result<LaunchedMpv> {
    let start = entries
        .get(start_index)
        .context("playlist start entry is missing")?;
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let (mut resources, trickplay_buffers) = prepare_runtime_artifacts_with_trickplay(
        &entries,
        start_index,
        &session.device_id,
        unique,
        force_trickplay,
    )?;

    let socket_str = resources.socket_path().to_string_lossy().into_owned();
    let auth_header = session.auth_header_value();
    let args = mpv_arguments(
        &start.decision.url,
        &socket_str,
        &auth_header,
        &start.options,
        resources.trickplay_dir(),
        entries.len() == 1,
    );

    let socket_path = resources.socket_path().to_path_buf();
    let child = spawn_mpv(&args, trickplay_buffers.as_ref())?;
    resources.set_child(child);
    let stream = {
        let child_ref = resources.child.as_mut().expect("child was just set");
        match wait_for_socket(&socket_path, child_ref).await {
            Ok(stream) => stream,
            Err(error) => {
                resources.terminate_and_reap().await;
                drop(trickplay_buffers);
                drop(resources);
                return Err(error);
            }
        }
    };

    Ok(LaunchedMpv {
        stream,
        resources,
        trickplay_buffers,
    })
}

fn build_ipc_playlist(entries: &[PlaylistEntry]) -> Vec<ipc::PlaylistConfig> {
    let use_ipc_resume = entries.len() > 1;
    entries
        .iter()
        .map(|entry| build_ipc_config(entry, use_ipc_resume))
        .collect()
}

async fn wait_for_loaded(rx: &mut mpsc::Receiver<ipc::MpvEvent>) -> Result<usize> {
    tokio::time::timeout(STARTUP_TIMEOUT, async {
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
    .unwrap_or_else(|_| Err(anyhow!("timed out waiting for mpv to load media")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{MediaSourceInfo, MediaStream};
    use crate::api::Client;
    use crate::playback::negotiate::{PLAY_DIRECT, PLAY_DIRECT_STREAM, PLAY_TRANSCODE};
    use crate::playback::process::create_private_dir;
    use serde_json::Value;
    use std::path::PathBuf;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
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
        let body = serde_json::from_slice(&request[header_end..]).unwrap();
        (line, body)
    }

    async fn respond_empty(socket: &mut TcpStream) {
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    }

    fn entry(item_id: &str) -> PlaylistEntry {
        PlaylistEntry {
            decision: StreamDecision {
                url: format!("https://example.test/{item_id}"),
                media_source: MediaSourceInfo {
                    id: Some(format!("src-{item_id}")),
                    ..Default::default()
                },
                play_method: PLAY_DIRECT_STREAM.into(),
                play_session_id: Some(format!("session-{item_id}")),
                resumable_ticks: None,
            },
            options: PlayOptions {
                item_id: item_id.into(),
                media_source_id: format!("src-{item_id}"),
                title: item_id.into(),
                aid: None,
                sid: None,
                subtitle_off: false,
                external_subtitles: Vec::new(),
                resume_ticks: None,
                play_method: PLAY_DIRECT_STREAM.into(),
                play_session_id: Some(format!("session-{item_id}")),
                trickplay: None,
                trickplay_pending: false,
            },
        }
    }

    fn spawn_fake_mpv(
        marker_dir: PathBuf,
    ) -> (UnixStream, PlaybackResources, tokio::task::JoinHandle<()>) {
        create_private_dir(&marker_dir).unwrap();
        let marker_file = marker_dir.join("active.sock");
        std::fs::write(&marker_file, b"").unwrap();
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut resources = PlaybackResources::new(marker_file, Vec::new(), None, Some(marker_dir));
        resources.set_child(child);

        let (server, client) = UnixStream::pair().unwrap();
        let peer_task = tokio::spawn(async move {
            let (read, mut write) = client.into_split();
            let mut lines = BufReader::new(read).lines();
            for _ in 0..6 {
                let _ = lines.next_line().await;
            }
            let _ = write.write_all(b"{\"event\":\"file-loaded\"}\n").await;
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("\"quit\"") {
                    let _ = write.write_all(b"{\"event\":\"shutdown\"}\n").await;
                    break;
                }
            }
        });

        (server, resources, peer_task)
    }

    #[test]
    fn build_ipc_playlist_skips_client_track_selection_when_transcoding() {
        let mut transcode = entry("t1");
        transcode.decision.play_method = PLAY_TRANSCODE.into();
        transcode.decision.media_source.media_streams = Some(vec![
            MediaStream {
                stream_type: "Audio".into(),
                index: Some(1),
                ..Default::default()
            },
            MediaStream {
                stream_type: "Subtitle".into(),
                index: Some(2),
                ..Default::default()
            },
        ]);
        transcode.options.aid = Some(1);
        transcode.options.sid = Some(2);

        let mut direct = entry("d1");
        direct.decision.play_method = PLAY_DIRECT.into();
        direct.decision.media_source.media_streams =
            transcode.decision.media_source.media_streams.clone();
        direct.options.aid = Some(1);
        direct.options.sid = Some(2);

        let configs = build_ipc_playlist(&[transcode, direct]);
        assert!(configs[0].audio.is_none());
        assert!(configs[0].subtitle.is_none());
        assert!(configs[0].external_subtitles.is_empty());

        assert_eq!(configs[1].audio.as_ref().unwrap().stream_index, 1);
        assert_eq!(configs[1].subtitle.as_ref().unwrap().stream_index, 2);
    }

    #[tokio::test]
    async fn playback_manager_replaces_active_session_and_cleans_up() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let reports = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (line, body) = read_http_request(&mut socket).await;
                respond_empty(&mut socket).await;
                seen.push((line, body));
            }
            seen
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session);

        let manager = PlaybackManager::new();
        assert!(!manager.is_active_sync());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir1 = std::env::temp_dir().join(format!("plenka-mgr-1-{unique}"));
        let dir2 = std::env::temp_dir().join(format!("plenka-mgr-2-{unique}"));

        let dir1_clone = dir1.clone();
        manager
            .play_playlist_with_launcher(
                &api,
                vec![entry("item-1")],
                0,
                move |_, _, _| async move {
                    let (stream, resources, _peer) = spawn_fake_mpv(dir1_clone);
                    Ok(LaunchedMpv {
                        stream,
                        resources,
                        trickplay_buffers: None,
                    })
                },
            )
            .await
            .unwrap();
        assert!(manager.is_active().await);
        assert!(manager.is_active_sync());
        assert!(dir1.exists());

        // Starting playback 2 must stop playback 1, report Stopped, and clean dir1.
        let dir2_clone = dir2.clone();
        manager
            .play_playlist_with_launcher(
                &api,
                vec![entry("item-2")],
                0,
                move |_, _, _| async move {
                    let (stream, resources, _peer) = spawn_fake_mpv(dir2_clone);
                    Ok(LaunchedMpv {
                        stream,
                        resources,
                        trickplay_buffers: None,
                    })
                },
            )
            .await
            .unwrap();
        assert!(manager.is_active().await);
        assert!(manager.is_active_sync());
        assert!(
            !dir1.exists(),
            "first playback resources must be cleaned up"
        );
        assert!(dir2.exists());

        manager.stop().await;
        assert!(!manager.is_active().await);
        assert!(!manager.is_active_sync());
        assert!(
            !dir2.exists(),
            "second playback resources must be cleaned up on stop"
        );

        let seen = reports.await.unwrap();
        assert!(seen[0].0.starts_with("POST /Sessions/Playing "));
        assert_eq!(seen[0].1["ItemId"], "item-1");
        assert!(seen[1].0.starts_with("POST /Sessions/Playing/Stopped "));
        assert_eq!(seen[1].1["ItemId"], "item-1");
        assert!(seen[2].0.starts_with("POST /Sessions/Playing "));
        assert_eq!(seen[2].1["ItemId"], "item-2");
    }

    #[tokio::test]
    async fn playback_manager_stop_on_logout_quits_mpv_reports_stopped_and_cleans_resources() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let reports = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (line, body) = read_http_request(&mut socket).await;
                respond_empty(&mut socket).await;
                seen.push((line, body));
            }
            seen
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("token-a".into());
        api.set_session(session);

        let manager = PlaybackManager::new();
        assert!(!manager.is_active_sync());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("plenka-logout-{unique}"));
        let dir_clone = dir.clone();

        manager
            .play_playlist_with_launcher(
                &api,
                vec![entry("movie-1")],
                0,
                move |_, _, _| async move {
                    let (stream, resources, _peer) = spawn_fake_mpv(dir_clone);
                    Ok(LaunchedMpv {
                        stream,
                        resources,
                        trickplay_buffers: None,
                    })
                },
            )
            .await
            .unwrap();
        assert!(manager.is_active().await);
        assert!(dir.exists());

        manager.stop().await;
        assert!(!manager.is_active().await);
        assert!(!manager.is_active_sync());
        assert!(!dir.exists());

        let seen = reports.await.unwrap();
        assert!(seen[0].0.starts_with("POST /Sessions/Playing "));
        assert_eq!(seen[0].1["ItemId"], "movie-1");
        assert!(seen[1].0.starts_with("POST /Sessions/Playing/Stopped "));
        assert_eq!(seen[1].1["ItemId"], "movie-1");
    }

    #[tokio::test]
    async fn play_prepared_with_rejects_stale_session_generation() {
        let (api, _) = Api::new(Client::new("http://127.0.0.1:1", "device".into()));
        let (session, stale_gen) = api.snapshot_with_generation();
        api.set_session(session.clone());
        let manager = PlaybackManager::new();
        manager
            .play_prepared_with_session_and_launcher(
                &api,
                session,
                stale_gen,
                PreparedPlayback {
                    entries: vec![entry("movie-1")],
                    start_index: 0,
                    start_entry_id: 0,
                    deferred: None,
                },
                |_, _, _| async { panic!("launcher must not run on stale generation") },
            )
            .await
            .unwrap();
        assert!(!manager.is_active().await);
    }

    #[tokio::test]
    async fn cancelling_replacement_still_serializes_previous_shutdown_before_next_launch() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (api, _) = Api::new(Client::new("http://127.0.0.1:1", "device".into()));
        let (session, gen) = api.snapshot_with_generation();
        let manager = PlaybackManager::new();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, finished_rx) = watch::channel(false);
        manager.inner.lock().await.active = Some(ActivePlayback {
            shutdown_tx: Some(shutdown_tx),
            finished_rx,
        });

        let spawn_play = |id: &str, flag: Arc<AtomicBool>| {
            let (m, a, s) = (manager.clone(), api.clone(), session.clone());
            let prep = PreparedPlayback {
                entries: vec![entry(id)],
                start_index: 0,
                start_entry_id: 0,
                deferred: None,
            };
            tokio::spawn(async move {
                m.play_prepared_with_session_and_launcher(
                    &a,
                    s,
                    gen,
                    prep,
                    move |_, _, _| async move {
                        flag.store(true, Ordering::SeqCst);
                        Err(anyhow!("stop after check"))
                    },
                )
                .await
            })
        };

        let (b_launched, c_launched) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let b_task = spawn_play("b", b_launched.clone());
        shutdown_rx.await.unwrap();
        b_task.abort();
        let _ = b_task.await;

        let c_task = spawn_play("c", c_launched.clone());
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!c_launched.load(Ordering::SeqCst));

        finished_tx.send(true).unwrap();
        assert!(c_task.await.unwrap().is_err());
        assert!(c_launched.load(Ordering::SeqCst) && !b_launched.load(Ordering::SeqCst));
    }
}
