use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch, Mutex};

use crate::api::{Api, Session};

use super::ipc;
use super::negotiate::{
    audio_selection, subtitle_selection, PlayOptions, PlaylistEntry, StreamDecision, PLAY_TRANSCODE,
};
use super::process::{
    mpv_arguments, prepare_runtime_artifacts, spawn_mpv, wait_for_socket, PlaybackResources,
};
use super::report::{report_loop, ReportContext};
use super::trickplay::TrickplayBuffers;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(4);

static GLOBAL_MANAGER: OnceLock<PlaybackManager> = OnceLock::new();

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
    http: reqwest::Client,
}

impl Default for PlaybackManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackManager {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("building playback HTTP client");
        Self {
            inner: Arc::new(Mutex::new(ManagerState::default())),
            startup: Arc::new(std::sync::Mutex::new(StartupState::default())),
            http,
        }
    }

    pub fn global() -> &'static Self {
        GLOBAL_MANAGER.get_or_init(Self::new)
    }

    /// Spawn mpv for a single item, replacing any active playback.
    pub async fn play(&self, api: &Api, decision: StreamDecision, opts: PlayOptions) -> Result<()> {
        self.play_playlist(
            api,
            vec![PlaylistEntry {
                decision,
                options: opts,
            }],
            0,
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
        self.play_playlist_with_launcher(api, entries, start_index, launch_mpv)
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
        let active = {
            let mut state = self.inner.lock().await;
            state.active.take()
        };
        if let Some(active) = active {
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

    pub(crate) async fn play_playlist_with_launcher<F, Fut>(
        &self,
        api: &Api,
        entries: Vec<PlaylistEntry>,
        start_index: usize,
        launcher: F,
    ) -> Result<()>
    where
        F: FnOnce(Vec<PlaylistEntry>, usize, Session) -> Fut,
        Fut: std::future::Future<Output = Result<LaunchedMpv>>,
    {
        if entries.get(start_index).is_none() {
            return Err(anyhow!("playlist start entry is missing"));
        }

        let (startup_gen, mut cancel_rx) = self.begin_startup();
        let mut guard = self.inner.lock().await;

        if !self.is_startup_current(startup_gen) {
            return Ok(());
        }
        if let Some(prev) = guard.active.take() {
            prev.stop().await;
        }
        if !self.is_startup_current(startup_gen) {
            return Ok(());
        }

        // Pin both the Session snapshot and generation once before launching mpv.
        let (session, generation) = api.snapshot_with_generation();
        let launched = tokio::select! {
            _ = wait_watch_true(&mut cancel_rx) => return Ok(()),
            res = launcher(entries.clone(), start_index, session.clone()) => res?,
        };

        if !self.is_startup_current(startup_gen) {
            drop(launched);
            return Ok(());
        }

        let LaunchedMpv {
            stream,
            mut resources,
            trickplay_buffers,
        } = launched;

        let (tx, mut rx) = mpsc::channel(64);
        let (ipc_commands, ipc_command_rx) = mpsc::channel(8);
        let ipc_playlist = build_ipc_playlist(&entries);
        let playlist_files = resources
            .playlist_files()
            .iter()
            .map(|(path, before)| (path.to_string_lossy().into_owned(), *before))
            .collect();
        tokio::spawn(ipc::playlist_reader(
            stream,
            tx.clone(),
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

        let active_index = match startup {
            Ok(index) => index,
            Err(error) => {
                resources.terminate_and_reap().await;
                drop(trickplay_buffers);
                drop(resources);
                return Err(error);
            }
        };

        if !self.is_startup_current(startup_gen) {
            resources.terminate_and_reap().await;
            drop(trickplay_buffers);
            drop(resources);
            return Ok(());
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (finished_tx, finished_rx) = watch::channel(false);

        tokio::spawn(report_loop(ReportContext {
            api: api.clone(),
            session,
            generation,
            http: self.http.clone(),
            entries,
            initial_index: active_index,
            rx,
            ipc_commands,
            resources,
            trickplay_buffers,
            shutdown_rx,
            finished_tx: Some(finished_tx),
        }));

        guard.active = Some(ActivePlayback {
            shutdown_tx: Some(shutdown_tx),
            finished_rx,
        });
        Ok(())
    }
}

/// Spawn mpv for the given stream and start watching it for playback reporting.
pub async fn play(api: &Api, decision: StreamDecision, opts: PlayOptions) -> Result<()> {
    PlaybackManager::global().play(api, decision, opts).await
}

/// Spawn mpv for an ordered playlist starting at `start_index`.
pub async fn play_playlist(
    api: &Api,
    entries: Vec<PlaylistEntry>,
    start_index: usize,
) -> Result<()> {
    PlaybackManager::global()
        .play_playlist(api, entries, start_index)
        .await
}

async fn launch_mpv(
    entries: Vec<PlaylistEntry>,
    start_index: usize,
    session: Session,
) -> Result<LaunchedMpv> {
    let start = entries
        .get(start_index)
        .context("playlist start entry is missing")?;
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let (mut resources, trickplay_buffers) =
        prepare_runtime_artifacts(&entries, start_index, &session.device_id, unique)?;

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
        .map(|entry| {
            let allow_client_tracks = entry.decision.play_method != PLAY_TRANSCODE;
            let external_subtitles = if allow_client_tracks {
                entry.options.external_subtitles.clone()
            } else {
                Vec::new()
            };
            let selected_external = external_subtitles.iter().any(|subtitle| subtitle.selected);
            let audio = allow_client_tracks
                .then(|| audio_selection(&entry.decision.media_source, entry.options.aid))
                .flatten();
            let subtitle = (allow_client_tracks && !selected_external)
                .then(|| subtitle_selection(&entry.decision.media_source, entry.options.sid))
                .flatten();
            ipc::PlaylistConfig {
                url: entry.decision.url.clone(),
                title: entry.options.title.clone(),
                audio,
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
    use crate::playback::negotiate::{PLAY_DIRECT, PLAY_DIRECT_STREAM};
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
                item_name: item_id.into(),
                media_source_id: format!("src-{item_id}"),
                title: item_id.into(),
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
                play_session_id: Some(format!("session-{item_id}")),
                device_id: "device".into(),
                trickplay: None,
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
            for _ in 0..4 {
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
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir1 = std::env::temp_dir().join(format!("jellyfin-mpv-mgr-1-{unique}"));
        let dir2 = std::env::temp_dir().join(format!("jellyfin-mpv-mgr-2-{unique}"));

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
        assert!(
            !dir1.exists(),
            "first playback resources must be cleaned up"
        );
        assert!(dir2.exists());

        manager.stop().await;
        assert!(!manager.is_active().await);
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
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("jellyfin-mpv-logout-{unique}"));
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
        assert!(!dir.exists());

        let seen = reports.await.unwrap();
        assert!(seen[0].0.starts_with("POST /Sessions/Playing "));
        assert_eq!(seen[0].1["ItemId"], "movie-1");
        assert!(seen[1].0.starts_with("POST /Sessions/Playing/Stopped "));
        assert_eq!(seen[1].1["ItemId"], "movie-1");
    }
}
