use std::collections::HashMap;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use super::ExternalSubtitle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSelection {
    pub stream_index: i64,
    pub position: usize,
}

pub type SubtitleSelection = TrackSelection;

#[derive(Debug, Clone)]
pub enum MpvEvent {
    Position(f64),
    Pause(bool),
    Loaded(usize),
    Error(String),
    Ended,
    Closed,
    TrickplayNeed(f64),
    TrickplayReady(i32),
}

#[derive(Debug, Clone)]
pub struct PlaylistConfig {
    pub url: String,
    pub title: String,
    pub audio: Option<TrackSelection>,
    pub subtitle: Option<SubtitleSelection>,
    pub external_subtitles: Vec<ExternalSubtitle>,
    pub subtitle_off: bool,
    pub resume_seconds: Option<f64>,
}

#[derive(Debug, Clone)]
pub enum MpvCommand {
    ScriptMessageTo {
        target: String,
        args: Vec<String>,
    },
    AppendPlaylist {
        entries: Vec<(usize, PlaylistConfig)>,
        playlist_file: String,
    },
    PrependPlaylist {
        entries: Vec<(usize, PlaylistConfig)>,
        playlist_file: String,
    },
    Quit,
}

impl MpvCommand {
    fn to_json(&self) -> String {
        match self {
            Self::ScriptMessageTo { target, args } => {
                let mut command = vec!["script-message-to".to_string(), target.clone()];
                command.extend(args.iter().cloned());
                json!({ "command": command }).to_string()
            }
            Self::AppendPlaylist { playlist_file, .. } => {
                json!({ "command": ["loadlist", playlist_file, "append"] }).to_string()
            }
            Self::PrependPlaylist { playlist_file, .. } => {
                json!({ "command": ["loadlist", playlist_file, "insert-at", 0] }).to_string()
            }
            Self::Quit => json!({ "command": ["quit"] }).to_string(),
        }
    }
}

struct IpcState {
    configs: HashMap<usize, PlaylistConfig>,
    mpv_order: Vec<usize>,
    loaded: bool,
    ever_loaded: bool,
    playlist_pos: usize,
    path: Option<String>,
    active_audio: Option<TrackSelection>,
    active_subtitle: Option<SubtitleSelection>,
    next_request_id: i64,
    pending_track_request_id: Option<i64>,
}

impl IpcState {
    fn new(initial: Vec<(usize, PlaylistConfig)>, start_pos: usize) -> Self {
        let mut configs = HashMap::with_capacity(initial.len());
        let mut mpv_order = Vec::with_capacity(initial.len());
        for (id, config) in initial {
            mpv_order.push(id);
            configs.insert(id, config);
        }
        Self {
            configs,
            mpv_order,
            loaded: false,
            ever_loaded: false,
            playlist_pos: start_pos,
            path: None,
            active_audio: None,
            active_subtitle: None,
            next_request_id: 10,
            pending_track_request_id: None,
        }
    }

    fn allocate_request_id(&mut self) -> i64 {
        self.next_request_id += 1;
        self.next_request_id
    }

    fn append_entries(&mut self, entries: Vec<(usize, PlaylistConfig)>) {
        for (id, config) in entries {
            self.mpv_order.push(id);
            self.configs.insert(id, config);
        }
    }

    fn prepend_entries(&mut self, entries: Vec<(usize, PlaylistConfig)>) {
        let added = entries.len();
        let mut ids = Vec::with_capacity(added);
        for (id, config) in entries {
            ids.push(id);
            self.configs.insert(id, config);
        }
        self.mpv_order.splice(0..0, ids);
        self.playlist_pos += added;
    }
}

/// Read JSON lines from mpv's IPC socket, translating them to `MpvEvent`s.
#[cfg(test)]
pub async fn reader(
    stream: UnixStream,
    tx: mpsc::Sender<MpvEvent>,
    subtitle: Option<SubtitleSelection>,
    external_subtitles: Vec<ExternalSubtitle>,
    subtitle_off: bool,
    commands: mpsc::Receiver<MpvCommand>,
) {
    playlist_reader(
        stream,
        tx,
        vec![PlaylistConfig {
            url: String::new(),
            title: String::new(),
            audio: None,
            subtitle,
            external_subtitles,
            subtitle_off,
            resume_seconds: None,
        }],
        Vec::new(),
        0,
        commands,
    )
    .await;
}

pub async fn playlist_reader(
    stream: UnixStream,
    tx: mpsc::Sender<MpvEvent>,
    playlist: Vec<PlaylistConfig>,
    playlist_files: Vec<(String, bool)>,
    start_index: usize,
    commands: mpsc::Receiver<MpvCommand>,
) {
    let initial = playlist.into_iter().enumerate().collect();
    playlist_reader_with_ids(stream, tx, initial, playlist_files, start_index, commands).await;
}

pub async fn playlist_reader_with_ids(
    stream: UnixStream,
    tx: mpsc::Sender<MpvEvent>,
    initial: Vec<(usize, PlaylistConfig)>,
    playlist_files: Vec<(String, bool)>,
    start_pos: usize,
    mut commands: mpsc::Receiver<MpvCommand>,
) {
    let (read, mut write) = stream.into_split();
    if send_initial_commands(&mut write, &playlist_files)
        .await
        .is_err()
    {
        let _ = tx.send(MpvEvent::Closed).await;
        return;
    }

    let mut lines = BufReader::new(read).lines();
    let mut state = IpcState::new(initial, start_pos);
    let mut commands_open = true;

    loop {
        tokio::select! {
            res = lines.next_line() => {
                let Ok(Some(line)) = res else {
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };

                if v.get("request_id").is_some() {
                    if handle_track_list_response(&mut write, &mut state, &v)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }

                let event = v.get("event").and_then(Value::as_str);
                if event == Some("client-message") {
                    handle_client_message(&v, &tx);
                    continue;
                }

                if is_initial_or_file_loaded(&v, event, &state)
                    && !handle_file_loaded(&mut write, &mut state, &tx)
                        .await
                        .unwrap_or(false)
                {
                    break;
                }

                match handle_mpv_event(event, &v, &mut state, &tx).await {
                    EventControl::Continue => {}
                    EventControl::Break => break,
                }
            }
            command = commands.recv(), if commands_open => {
                match command {
                    Some(command) => {
                        let json_line = command.to_json();
                        match command {
                            MpvCommand::AppendPlaylist { entries, .. } => {
                                state.append_entries(entries);
                            }
                            MpvCommand::PrependPlaylist { entries, .. } => {
                                state.prepend_entries(entries);
                            }
                            MpvCommand::ScriptMessageTo { .. } | MpvCommand::Quit => {}
                        }
                        if write_raw_line(&mut write, &json_line).await.is_err() {
                            break;
                        }
                        let _ = write.flush().await;
                    }
                    None => commands_open = false,
                }
            }
        }
    }

    let _ = tx.send(MpvEvent::Closed).await;
}

enum EventControl {
    Continue,
    Break,
}

async fn send_initial_commands(
    write: &mut OwnedWriteHalf,
    playlist_files: &[(String, bool)],
) -> Result<()> {
    for (path, insert_before) in playlist_files {
        let command = if *insert_before {
            json!({ "command": ["loadlist", path, "insert-at", 0] })
        } else {
            json!({ "command": ["loadlist", path, "append"] })
        };
        write_json_line(write, &command).await?;
    }

    let observes = [
        json!({ "command": ["observe_property", 0, "time-pos"] }),
        json!({ "command": ["observe_property", 1, "pause"] }),
        json!({ "command": ["observe_property", 2, "path"] }),
        json!({ "command": ["observe_property", 3, "playlist-pos"] }),
    ];
    for cmd in observes {
        write_json_line(write, &cmd).await?;
    }
    write.flush().await.context("flushing initial mpv IPC")?;
    Ok(())
}

async fn write_json_line(write: &mut OwnedWriteHalf, payload: &Value) -> Result<()> {
    write_raw_line(write, &payload.to_string()).await
}

async fn write_raw_line(write: &mut OwnedWriteHalf, line: &str) -> Result<()> {
    write.write_all(line.as_bytes()).await?;
    write.write_all(b"\n").await?;
    Ok(())
}

fn handle_client_message(v: &Value, tx: &mpsc::Sender<MpvEvent>) {
    if let Some(seconds) =
        client_message_arg(v, "jellyfin-trickplay-need").and_then(|value| value.parse().ok())
    {
        let _ = tx.try_send(MpvEvent::TrickplayNeed(seconds));
    } else if let Some(fd) = client_message_arg(v, "jellyfin-trickplay-ready")
        .and_then(|value| value.trim_start_matches('@').parse().ok())
    {
        let _ = tx.try_send(MpvEvent::TrickplayReady(fd));
    }
}

fn is_initial_or_file_loaded(v: &Value, event: Option<&str>, state: &IpcState) -> bool {
    if state.loaded {
        return false;
    }
    let has_position = event == Some("property-change")
        && v.get("name").and_then(Value::as_str) == Some("time-pos")
        && v.get("data").and_then(Value::as_f64).is_some();
    event == Some("file-loaded") || (!state.ever_loaded && has_position)
}

async fn handle_file_loaded(
    write: &mut OwnedWriteHalf,
    state: &mut IpcState,
    tx: &mpsc::Sender<MpvEvent>,
) -> Result<bool> {
    state.loaded = true;
    state.ever_loaded = true;
    let entry_id = state
        .path
        .as_deref()
        .and_then(|path| {
            state
                .mpv_order
                .iter()
                .copied()
                .find(|id| state.configs.get(id).is_some_and(|cfg| cfg.url == path))
        })
        .or_else(|| state.mpv_order.get(state.playlist_pos).copied())
        .or_else(|| state.mpv_order.last().copied());
    let Some(entry_id) = entry_id else {
        let _ = tx
            .send(MpvEvent::Error("playlist entry is missing".into()))
            .await;
        return Ok(true);
    };
    let Some(config) = state.configs.get_mut(&entry_id) else {
        let _ = tx
            .send(MpvEvent::Error("playlist entry is missing".into()))
            .await;
        return Ok(true);
    };

    state.active_audio = config.audio.clone();
    state.active_subtitle = config.subtitle.clone();
    state.pending_track_request_id = None;

    if !config.title.is_empty() {
        write_json_line(
            write,
            &json!({ "command": ["set_property", "force-media-title", config.title] }),
        )
        .await?;
    }
    for external in &config.external_subtitles {
        let flags = if external.selected { "select" } else { "auto" };
        write_json_line(
            write,
            &json!({ "command": ["sub-add", external.url, flags, external.title] }),
        )
        .await?;
    }
    if config.subtitle_off {
        write_json_line(write, &json!({ "command": ["set_property", "sid", "no"] })).await?;
    }
    let needs_track_list = state.active_audio.is_some() || state.active_subtitle.is_some();
    let resume_seconds = config
        .resume_seconds
        .take()
        .filter(|seconds| *seconds > 0.0);

    if needs_track_list {
        let request_id = state.allocate_request_id();
        state.pending_track_request_id = Some(request_id);
        write_json_line(
            write,
            &json!({ "command": ["get_property", "track-list"], "request_id": request_id }),
        )
        .await?;
    }
    if let Some(seconds) = resume_seconds {
        write_json_line(
            write,
            &json!({ "command": ["set_property", "time-pos", seconds] }),
        )
        .await?;
    }

    write.flush().await?;
    Ok(tx.send(MpvEvent::Loaded(entry_id)).await.is_ok())
}

async fn handle_track_list_response(
    write: &mut OwnedWriteHalf,
    state: &mut IpcState,
    response: &Value,
) -> Result<()> {
    let Some(expected_id) = state.pending_track_request_id else {
        return Ok(());
    };
    if response.get("request_id").and_then(Value::as_i64) != Some(expected_id) {
        return Ok(());
    }
    state.pending_track_request_id = None;

    if response.get("error").and_then(Value::as_str) != Some("success") {
        return Ok(());
    }

    let mut wrote = false;
    if let Some(selection) = state.active_audio.as_ref() {
        if let Some(track_id) = track_id(response, "audio", selection) {
            write_json_line(
                write,
                &json!({ "command": ["set_property", "aid", track_id] }),
            )
            .await?;
            wrote = true;
        }
    }
    if let Some(selection) = state.active_subtitle.as_ref() {
        if let Some(track_id) = track_id(response, "sub", selection) {
            write_json_line(
                write,
                &json!({ "command": ["set_property", "sid", track_id] }),
            )
            .await?;
            wrote = true;
        }
    }
    if wrote {
        write.flush().await?;
    }
    Ok(())
}

async fn handle_mpv_event(
    event: Option<&str>,
    v: &Value,
    state: &mut IpcState,
    tx: &mpsc::Sender<MpvEvent>,
) -> EventControl {
    match event {
        Some("property-change") => {
            let name = v.get("name").and_then(Value::as_str).unwrap_or("");
            match name {
                "time-pos" => {
                    if let Some(secs) = v.get("data").and_then(Value::as_f64) {
                        if tx.send(MpvEvent::Position(secs)).await.is_err() {
                            return EventControl::Break;
                        }
                    }
                }
                "pause" => {
                    if let Some(paused) = v.get("data").and_then(Value::as_bool) {
                        if tx.send(MpvEvent::Pause(paused)).await.is_err() {
                            return EventControl::Break;
                        }
                    }
                }
                "path" => {
                    state.path = v.get("data").and_then(Value::as_str).map(str::to_string);
                }
                "playlist-pos" => {
                    if let Some(index) = v.get("data").and_then(Value::as_u64) {
                        state.playlist_pos = index as usize;
                    }
                }
                _ => {}
            }
        }
        Some("end-file") => {
            state.loaded = false;
            state.pending_track_request_id = None;
            let event = parse_end_file_event(v);
            if tx.send(event).await.is_err() {
                return EventControl::Break;
            }
        }
        Some("quit" | "shutdown") => return EventControl::Break,
        _ => {}
    }
    EventControl::Continue
}

fn parse_end_file_event(v: &Value) -> MpvEvent {
    let reason = v.get("reason").and_then(Value::as_str).unwrap_or("");
    if reason == "error" {
        let detail = v
            .get("file_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(reason);
        MpvEvent::Error(detail.to_string())
    } else {
        MpvEvent::Ended
    }
}

fn client_message_arg<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    let args = value.get("args")?.as_array()?;
    (args.first()?.as_str()? == name)
        .then(|| args.get(1)?.as_str())
        .flatten()
}

pub fn track_id(response: &Value, mpv_type: &str, selection: &TrackSelection) -> Option<i64> {
    let tracks = response.get("data")?.as_array()?;
    tracks
        .iter()
        .find(|track| {
            track.get("type").and_then(Value::as_str) == Some(mpv_type)
                && track.get("ff-index").and_then(Value::as_i64) == Some(selection.stream_index)
        })
        .or_else(|| {
            tracks
                .iter()
                .filter(|track| track.get("type").and_then(Value::as_str) == Some(mpv_type))
                .nth(selection.position)
        })
        .and_then(|track| track.get("id").and_then(Value::as_i64))
}

#[cfg(test)]
pub(crate) fn subtitle_track_id(response: &Value, selection: &SubtitleSelection) -> Option<i64> {
    track_id(response, "sub", selection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn no_commands() -> mpsc::Receiver<MpvCommand> {
        mpsc::channel(1).1
    }

    async fn drain_initial_observes(
        lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    ) {
        for _ in 0..4 {
            let line = lines.next_line().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["command"][0], "observe_property");
        }
    }

    #[tokio::test]
    async fn late_connection_selects_subtitle_and_reports_loaded_only_once() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (server, client) = UnixStream::pair().unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            let task = tokio::spawn(reader(
                server,
                tx,
                Some(SubtitleSelection {
                    stream_index: 7,
                    position: 1,
                }),
                Vec::new(),
                false,
                no_commands(),
            ));
            let (read, mut write) = client.into_split();
            let mut lines = BufReader::new(read).lines();
            drain_initial_observes(&mut lines).await;
            write.write_all(b"{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":null}\n{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":0.0}\n").await.unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(0))));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Position(0.0))));
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                request["command"],
                serde_json::json!(["get_property", "track-list"])
            );
            let req_id = request["request_id"].as_i64().unwrap();
            write
                .write_all(
                    format!(
                        "{{\"request_id\":{req_id},\"error\":\"success\",\"data\":[{{\"type\":\"sub\",\"ff-index\":7,\"id\":2}}]}}\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let command: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                command["command"],
                serde_json::json!(["set_property", "sid", 2])
            );
            write.write_all(b"{\"event\":\"file-loaded\"}\n{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":1.0}\n{\"event\":\"shutdown\"}\n").await.unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Position(1.0))));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Closed)));
            task.await.unwrap();
        })
        .await
        .expect("IPC startup handshake timed out");
    }

    #[tokio::test]
    async fn forwards_trickplay_window_requests() {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let task = tokio::spawn(reader(server, tx, None, Vec::new(), false, no_commands()));
        let (read, mut write) = client.into_split();
        let mut lines = BufReader::new(read).lines();
        drain_initial_observes(&mut lines).await;
        write
            .write_all(
                b"{\"event\":\"client-message\",\"args\":[\"jellyfin-trickplay-need\",\"42.5\"]}\n",
            )
            .await
            .unwrap();

        assert!(matches!(
            rx.recv().await,
            Some(MpvEvent::TrickplayNeed(seconds)) if seconds == 42.5
        ));
        write
            .write_all(
                b"{\"event\":\"client-message\",\"args\":[\"jellyfin-trickplay-ready\",\"@17\"]}\n",
            )
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(MpvEvent::TrickplayReady(17))
        ));
        task.abort();
    }

    #[tokio::test]
    async fn sends_commands_over_the_persistent_connection() {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let (commands, command_rx) = mpsc::channel(1);
        let task = tokio::spawn(reader(server, tx, None, Vec::new(), false, command_rx));
        let (read, mut write) = client.into_split();
        let mut lines = BufReader::new(read).lines();
        drain_initial_observes(&mut lines).await;

        commands
            .send(MpvCommand::ScriptMessageTo {
                target: "thumbfast".into(),
                args: vec!["test".into()],
            })
            .await
            .unwrap();
        let command: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            command["command"],
            serde_json::json!(["script-message-to", "thumbfast", "test"])
        );

        commands.send(MpvCommand::Quit).await.unwrap();
        let quit_cmd: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(quit_cmd["command"], serde_json::json!(["quit"]));

        write
            .write_all(b"{\"event\":\"shutdown\"}\n")
            .await
            .unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn playlist_survives_file_boundaries_and_keeps_season_order() {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let config = |number: usize| PlaylistConfig {
            url: format!("https://server.test/episode-{number}"),
            title: format!("Episode {number}"),
            audio: None,
            subtitle: None,
            external_subtitles: Vec::new(),
            subtitle_off: false,
            resume_seconds: None,
        };
        let task = tokio::spawn(playlist_reader(
            server,
            tx,
            vec![config(1), config(2), config(3)],
            vec![
                ("/tmp/jellyfin-before.m3u8".into(), true),
                ("/tmp/jellyfin-after.m3u8".into(), false),
            ],
            1,
            no_commands(),
        ));
        let (read, mut write) = client.into_split();
        let mut lines = BufReader::new(read).lines();

        let load_before: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let load_after: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            load_before["command"],
            json!(["loadlist", "/tmp/jellyfin-before.m3u8", "insert-at", 0])
        );
        assert_eq!(
            load_after["command"],
            json!(["loadlist", "/tmp/jellyfin-after.m3u8", "append"])
        );
        drain_initial_observes(&mut lines).await;

        write.write_all(b"{\"event\":\"property-change\",\"name\":\"playlist-pos\",\"data\":1}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/episode-2\"}\n{\"event\":\"file-loaded\"}\n").await.unwrap();
        assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(1))));
        write
            .write_all(b"{\"event\":\"end-file\",\"reason\":\"eof\"}\n")
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(MpvEvent::Ended)));
        write.write_all(b"{\"event\":\"property-change\",\"name\":\"playlist-pos\",\"data\":2}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/episode-3\"}\n{\"event\":\"file-loaded\"}\n").await.unwrap();
        assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(2))));
        write
            .write_all(b"{\"event\":\"shutdown\"}\n")
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(MpvEvent::Closed)));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn external_subtitles_are_added_with_titles_without_selecting_all_of_them() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (server, client) = UnixStream::pair().unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            let task = tokio::spawn(reader(
                server,
                tx,
                None,
                vec![
                    ExternalSubtitle {
                        url: "https://server.test/subtitles/english.vtt".into(),
                        title: "English".into(),
                        selected: true,
                    },
                    ExternalSubtitle {
                        url: "https://server.test/subtitles/french.vtt".into(),
                        title: "French SDH".into(),
                        selected: false,
                    },
                ],
                false,
                no_commands(),
            ));
            let (read, mut write) = client.into_split();
            let mut lines = BufReader::new(read).lines();
            drain_initial_observes(&mut lines).await;
            write
                .write_all(b"{\"event\":\"file-loaded\"}\n")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(0))));
            let first: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let second: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                first["command"],
                serde_json::json!([
                    "sub-add",
                    "https://server.test/subtitles/english.vtt",
                    "select",
                    "English"
                ])
            );
            assert_eq!(
                second["command"],
                serde_json::json!([
                    "sub-add",
                    "https://server.test/subtitles/french.vtt",
                    "auto",
                    "French SDH"
                ])
            );
            write
                .write_all(b"{\"event\":\"shutdown\"}\n")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Closed)));
            task.await.unwrap();
        })
        .await
        .expect("external subtitle IPC setup timed out");
    }

    #[test]
    fn selected_subtitle_uses_mpv_track_id_not_jellyfin_index() {
        let tracks = serde_json::json!({"data": [
            {"id": 1, "type": "audio"},
            {"id": 4, "type": "sub", "ff-index": 3},
            {"id": 9, "type": "sub", "ff-index": 7}
        ]});

        assert_eq!(
            subtitle_track_id(
                &tracks,
                &SubtitleSelection {
                    stream_index: 7,
                    position: 1,
                },
            ),
            Some(9)
        );
    }

    #[tokio::test]
    async fn ipc_reader_reports_position_pause_and_end_of_file() {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(reader(server, tx, None, Vec::new(), false, no_commands()));
        let (read_half, mut write_half) = client.into_split();
        let mut lines = BufReader::new(read_half).lines();
        drain_initial_observes(&mut lines).await;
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
            Some(MpvEvent::Loaded(0))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("position event timed out"),
            Some(MpvEvent::Position(position)) if position == 12.5
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("pause event timed out"),
            Some(MpvEvent::Pause(true))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("end event timed out"),
            Some(MpvEvent::Ended)
        ));
    }

    #[tokio::test]
    async fn monotonic_request_id_ignores_stale_track_list_and_resolves_audio_ff_index() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (server, client) = UnixStream::pair().unwrap();
            let (tx, mut rx) = mpsc::channel(16);
            let playlist = vec![
                PlaylistConfig {
                    url: "https://server.test/ep1".into(),
                    title: "Ep 1".into(),
                    audio: Some(TrackSelection {
                        stream_index: 5,
                        position: 1,
                    }),
                    subtitle: None,
                    external_subtitles: Vec::new(),
                    subtitle_off: false,
                    resume_seconds: None,
                },
                PlaylistConfig {
                    url: "https://server.test/ep2".into(),
                    title: "Ep 2".into(),
                    audio: Some(TrackSelection {
                        stream_index: 9,
                        position: 0,
                    }),
                    subtitle: Some(TrackSelection {
                        stream_index: 12,
                        position: 0,
                    }),
                    external_subtitles: Vec::new(),
                    subtitle_off: false,
                    resume_seconds: None,
                },
            ];
            let task = tokio::spawn(playlist_reader(
                server,
                tx,
                playlist,
                Vec::new(),
                0,
                no_commands(),
            ));
            let (read, mut write) = client.into_split();
            let mut lines = BufReader::new(read).lines();
            drain_initial_observes(&mut lines).await;

            // Load episode 0 -> get_property track-list with req1
            write
                .write_all(b"{\"event\":\"property-change\",\"name\":\"playlist-pos\",\"data\":0}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/ep1\"}\n{\"event\":\"file-loaded\"}\n")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(0))));
            // Skip force-media-title
            let _ = lines.next_line().await.unwrap().unwrap();
            let req1: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let req1_id = req1["request_id"].as_i64().unwrap();

            // Immediately transition to episode 1 BEFORE req1 response arrives!
            write
                .write_all(b"{\"event\":\"end-file\",\"reason\":\"eof\"}\n{\"event\":\"property-change\",\"name\":\"playlist-pos\",\"data\":1}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/ep2\"}\n{\"event\":\"file-loaded\"}\n")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Ended)));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(1))));
            let _ = lines.next_line().await.unwrap().unwrap(); // force-media-title
            let req2: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let req2_id = req2["request_id"].as_i64().unwrap();
            assert!(req2_id > req1_id);

            // Stale req1 response arrives now -> must be ignored!
            write
                .write_all(
                    format!(
                        "{{\"request_id\":{req1_id},\"error\":\"success\",\"data\":[{{\"id\":99,\"type\":\"audio\",\"ff-index\":5}}]}}\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            // Fresh req2 response arrives -> resolves aid=3 and sid=4
            write
                .write_all(
                    format!(
                        "{{\"request_id\":{req2_id},\"error\":\"success\",\"data\":[{{\"id\":1,\"type\":\"audio\",\"ff-index\":2}},{{\"id\":3,\"type\":\"audio\",\"ff-index\":9}},{{\"id\":4,\"type\":\"sub\",\"ff-index\":12}}]}}\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let cmd_aid: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let cmd_sid: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(cmd_aid["command"], json!(["set_property", "aid", 3]));
            assert_eq!(cmd_sid["command"], json!(["set_property", "sid", 4]));

            write.write_all(b"{\"event\":\"shutdown\"}\n").await.unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Closed)));
            task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn resume_seconds_applies_only_on_first_visit_to_episode() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (server, client) = UnixStream::pair().unwrap();
            let (tx, mut rx) = mpsc::channel(16);
            let playlist = vec![
                PlaylistConfig {
                    url: "https://server.test/ep1".into(),
                    title: String::new(),
                    audio: None,
                    subtitle: None,
                    external_subtitles: Vec::new(),
                    subtitle_off: false,
                    resume_seconds: Some(45.5),
                },
                PlaylistConfig {
                    url: "https://server.test/ep2".into(),
                    title: String::new(),
                    audio: None,
                    subtitle: None,
                    external_subtitles: Vec::new(),
                    subtitle_off: false,
                    resume_seconds: None,
                },
            ];
            let task = tokio::spawn(playlist_reader(
                server,
                tx,
                playlist,
                Vec::new(),
                0,
                no_commands(),
            ));
            let (read, mut write) = client.into_split();
            let mut lines = BufReader::new(read).lines();
            drain_initial_observes(&mut lines).await;

            // First visit to ep1 seeks to 45.5s.
            write
                .write_all(b"{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/ep1\"}\n{\"event\":\"file-loaded\"}\n")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(0))));
            let seek_cmd: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(seek_cmd["command"], json!(["set_property", "time-pos", 45.5]));

            // Visit ep2, then revisit ep1 -> must NOT seek again!
            write
                .write_all(b"{\"event\":\"end-file\",\"reason\":\"eof\"}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/ep2\"}\n{\"event\":\"file-loaded\"}\n{\"event\":\"end-file\",\"reason\":\"eof\"}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/ep1\"}\n{\"event\":\"file-loaded\"}\n")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Ended)));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(1))));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Ended)));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(0))));

            write.write_all(b"{\"event\":\"shutdown\"}\n").await.unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Closed)));
            assert!(lines.next_line().await.unwrap().is_none());
            task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn end_file_error_preserves_file_error_detail() {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let task = tokio::spawn(reader(server, tx, None, Vec::new(), false, no_commands()));
        let (read, mut write) = client.into_split();
        let mut lines = BufReader::new(read).lines();
        drain_initial_observes(&mut lines).await;

        write
            .write_all(
                b"{\"event\":\"end-file\",\"reason\":\"error\",\"file_error\":\"loading failed\"}\n{\"event\":\"shutdown\"}\n",
            )
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(MpvEvent::Error(reason)) if reason == "loading failed"
        ));
        assert!(matches!(rx.recv().await, Some(MpvEvent::Closed)));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn broken_socket_exits_reader_cleanly_during_external_subtitle_setup() {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let subs = (0..20)
            .map(|i| ExternalSubtitle {
                url: format!("https://server.test/sub/{i}.vtt"),
                title: format!("Sub {i}"),
                selected: i == 0,
            })
            .collect();
        let task = tokio::spawn(reader(server, tx, None, subs, false, no_commands()));
        let (read, mut write) = client.into_split();
        let mut lines = BufReader::new(read).lines();
        drain_initial_observes(&mut lines).await;
        write
            .write_all(b"{\"event\":\"file-loaded\"}\n")
            .await
            .unwrap();
        drop(lines);
        drop(write);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv()).await,
            Ok(Some(MpvEvent::Closed) | Some(MpvEvent::Loaded(0)))
        ));
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn dynamic_append_and_prepend_keep_stable_entry_ids() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (server, client) = UnixStream::pair().unwrap();
            let (tx, mut rx) = mpsc::channel(16);
            let (cmd_tx, cmd_rx) = mpsc::channel(8);
            let config = |number: usize| PlaylistConfig {
                url: format!("https://server.test/episode-{number}"),
                title: format!("Episode {number}"),
                audio: None,
                subtitle: None,
                external_subtitles: Vec::new(),
                subtitle_off: false,
                resume_seconds: None,
            };

            // Start with only episode 2 (entry_id = 1).
            let task = tokio::spawn(playlist_reader_with_ids(
                server,
                tx,
                vec![(1, config(2))],
                Vec::new(),
                0,
                cmd_rx,
            ));
            let (read, mut write) = client.into_split();
            let mut lines = BufReader::new(read).lines();
            drain_initial_observes(&mut lines).await;

            // Load start episode -> reports stable entry_id = 1.
            write
                .write_all(
                    b"{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/episode-2\"}\n{\"event\":\"file-loaded\"}\n",
                )
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(1))));
            let title_cmd: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                title_cmd["command"],
                json!(["set_property", "force-media-title", "Episode 2"])
            );

            // Lazily append episode 3 (entry_id = 2).
            cmd_tx
                .send(MpvCommand::AppendPlaylist {
                    entries: vec![(2, config(3))],
                    playlist_file: "/tmp/after-1.m3u8".into(),
                })
                .await
                .unwrap();
            let append_cmd: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                append_cmd["command"],
                json!(["loadlist", "/tmp/after-1.m3u8", "append"])
            );

            // Lazily prepend episode 1 (entry_id = 0).
            cmd_tx
                .send(MpvCommand::PrependPlaylist {
                    entries: vec![(0, config(1))],
                    playlist_file: "/tmp/before-2.m3u8".into(),
                })
                .await
                .unwrap();
            let prepend_cmd: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                prepend_cmd["command"],
                json!(["loadlist", "/tmp/before-2.m3u8", "insert-at", 0])
            );

            // Skip to episode 3 -> resolves stable entry_id = 2.
            write
                .write_all(
                    b"{\"event\":\"end-file\",\"reason\":\"eof\"}\n{\"event\":\"property-change\",\"name\":\"playlist-pos\",\"data\":2}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/episode-3\"}\n{\"event\":\"file-loaded\"}\n",
                )
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Ended)));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(2))));

            // Skip back to prepended episode 1 -> resolves stable entry_id = 0.
            write
                .write_all(
                    b"{\"event\":\"end-file\",\"reason\":\"redirect\"}\n{\"event\":\"property-change\",\"name\":\"playlist-pos\",\"data\":0}\n{\"event\":\"property-change\",\"name\":\"path\",\"data\":\"https://server.test/episode-1\"}\n{\"event\":\"file-loaded\"}\n",
                )
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Ended)));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(0))));

            write
                .write_all(b"{\"event\":\"shutdown\"}\n")
                .await
                .unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Closed)));
            task.await.unwrap();
        })
        .await
        .expect("dynamic playlist test timed out");
    }
}
