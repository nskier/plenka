use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use super::ExternalSubtitle;

#[derive(Debug, Clone)]
pub struct SubtitleSelection {
    pub stream_index: i64,
    pub position: usize,
}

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
    pub subtitle: Option<SubtitleSelection>,
    pub external_subtitles: Vec<ExternalSubtitle>,
    pub subtitle_off: bool,
    pub resume_seconds: Option<f64>,
}

#[derive(Debug, Clone)]
pub enum MpvCommand {
    ScriptMessageTo { target: String, args: Vec<String> },
}

impl MpvCommand {
    fn to_json(&self) -> String {
        match self {
            Self::ScriptMessageTo { target, args } => {
                let mut command = vec!["script-message-to".to_string(), target.clone()];
                command.extend(args.iter().cloned());
                json!({ "command": command }).to_string()
            }
        }
    }
}

/// Read JSON lines from mpv's IPC socket, translating them to `MpvEvent`s.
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
    mut commands: mpsc::Receiver<MpvCommand>,
) {
    let (read, mut write) = stream.into_split();
    if !playlist_files.is_empty() {
        for (path, insert_before) in playlist_files {
            let command = if insert_before {
                json!({ "command": ["loadlist", path, "insert-at", 0] })
            } else {
                json!({ "command": ["loadlist", path, "append"] })
            }
            .to_string();
            if write.write_all(command.as_bytes()).await.is_err()
                || write.write_all(b"\n").await.is_err()
            {
                return;
            }
        }
    } else {
        for (index, entry) in playlist.iter().enumerate() {
            if index == start_index {
                continue;
            }
            let command = json!({
                "command": [
                    "loadfile",
                    entry.url,
                    "append",
                    -1,
                    { "force-media-title": entry.title }
                ]
            })
            .to_string();
            if write.write_all(command.as_bytes()).await.is_err()
                || write.write_all(b"\n").await.is_err()
            {
                return;
            }
        }
    }
    let observes = [
        "{\"command\":[\"observe_property\",0,\"time-pos\"]}",
        "{\"command\":[\"observe_property\",1,\"pause\"]}",
        "{\"command\":[\"observe_property\",2,\"eof-reached\"]}",
        "{\"command\":[\"observe_property\",3,\"path\"]}",
        "{\"command\":[\"observe_property\",4,\"playlist-pos\"]}",
    ];
    for cmd in observes {
        if write.write_all(cmd.as_bytes()).await.is_err() {
            return;
        }
        if write.write_all(b"\n").await.is_err() {
            return;
        }
        if write.flush().await.is_err() {
            return;
        }
    }

    let mut lines = BufReader::new(read).lines();
    let mut loaded = false;
    let mut ever_loaded = false;
    let mut playlist_pos = start_index;
    let mut path = None::<String>;
    let mut subtitle = None::<SubtitleSelection>;
    let mut commands_open = true;
    loop {
        let line = match tokio::select! {
            line = lines.next_line() => line,
            command = commands.recv(), if commands_open => {
                match command {
                    Some(command) => {
                        if write.write_all(command.to_json().as_bytes()).await.is_err()
                            || write.write_all(b"\n").await.is_err()
                        {
                            break;
                        }
                    }
                    None => commands_open = false,
                }
                continue;
            }
        } {
            Ok(Some(line)) => line,
            _ => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("request_id").and_then(|id| id.as_i64()) == Some(4) {
            if let Some(selection) = subtitle.as_ref() {
                if let Some(track_id) = subtitle_track_id(&v, selection) {
                    let command =
                        format!("{{\"command\":[\"set_property\",\"sid\",{track_id}]}}\n");
                    let _ = write.write_all(command.as_bytes()).await;
                    let _ = write.flush().await;
                }
            }
            continue;
        }
        let event = v.get("event").and_then(Value::as_str);
        if event == Some("client-message") {
            if let Some(seconds) = client_message_arg(&v, "jellyfin-trickplay-need")
                .and_then(|value| value.parse().ok())
            {
                let _ = tx.try_send(MpvEvent::TrickplayNeed(seconds));
            } else if let Some(fd) = client_message_arg(&v, "jellyfin-trickplay-ready")
                .and_then(|value| value.trim_start_matches('@').parse().ok())
            {
                let _ = tx.try_send(MpvEvent::TrickplayReady(fd));
            }
            continue;
        }
        let has_position = event == Some("property-change")
            && v.get("name").and_then(Value::as_str) == Some("time-pos")
            && v.get("data").and_then(Value::as_f64).is_some();
        if !loaded && (event == Some("file-loaded") || (!ever_loaded && has_position)) {
            loaded = true;
            ever_loaded = true;
            let index = path
                .as_deref()
                .and_then(|path| playlist.iter().position(|entry| entry.url == path))
                .unwrap_or(playlist_pos)
                .min(playlist.len().saturating_sub(1));
            let Some(config) = playlist.get(index) else {
                let _ = tx
                    .send(MpvEvent::Error("playlist entry is missing".into()))
                    .await;
                continue;
            };
            subtitle = config.subtitle.clone();
            if !config.title.is_empty() {
                let command =
                    json!({ "command": ["set_property", "force-media-title", config.title] })
                        .to_string();
                let _ = write.write_all(command.as_bytes()).await;
                let _ = write.write_all(b"\n").await;
            }
            for external in &config.external_subtitles {
                let flags = if external.selected { "select" } else { "auto" };
                let command = json!({
                    "command": ["sub-add", external.url, flags, external.title],
                })
                .to_string();
                if write.write_all(command.as_bytes()).await.is_err()
                    || write.write_all(b"\n").await.is_err()
                {
                    break;
                }
            }
            if config.subtitle_off
                && write
                    .write_all(b"{\"command\":[\"set_property\",\"sid\",\"no\"]}\n")
                    .await
                    .is_err()
            {
                break;
            }
            if subtitle.is_some() {
                if write
                    .write_all(
                        b"{\"command\":[\"get_property\",\"track-list\"],\"request_id\":4}\n",
                    )
                    .await
                    .is_err()
                {
                    break;
                }
            }
            if let Some(seconds) = config.resume_seconds.filter(|seconds| *seconds > 0.0) {
                let command =
                    json!({ "command": ["set_property", "time-pos", seconds] }).to_string();
                let _ = write.write_all(command.as_bytes()).await;
                let _ = write.write_all(b"\n").await;
            }
            let _ = write.flush().await;
            if tx.send(MpvEvent::Loaded(index)).await.is_err() {
                return;
            }
        }
        match event {
            Some("property-change") => {
                let name = v.get("name").and_then(|n| n.as_str()).unwrap_or("");
                match name {
                    "time-pos" => {
                        if let Some(secs) = v.get("data").and_then(|d| d.as_f64()) {
                            if tx.send(MpvEvent::Position(secs)).await.is_err() {
                                break;
                            }
                        }
                    }
                    "pause" => {
                        if let Some(p) = v.get("data").and_then(|d| d.as_bool()) {
                            if tx.send(MpvEvent::Pause(p)).await.is_err() {
                                break;
                            }
                        }
                    }
                    "path" => {
                        path = v.get("data").and_then(Value::as_str).map(str::to_string);
                    }
                    "playlist-pos" => {
                        if let Some(index) = v.get("data").and_then(Value::as_u64) {
                            playlist_pos = index as usize;
                        }
                    }
                    "eof-reached" => {
                        // `end-file` is the authoritative playlist boundary.
                    }
                    _ => {}
                }
            }
            Some("end-file") => {
                loaded = false;
                let reason = v.get("reason").and_then(|r| r.as_str()).unwrap_or("");
                let event = if reason == "error" {
                    MpvEvent::Error(reason.to_string())
                } else {
                    MpvEvent::Ended
                };
                let _ = tx.send(event).await;
            }
            Some("quit" | "shutdown") => {
                let _ = tx.send(MpvEvent::Closed).await;
                return;
            }
            _ => {}
        }
    }
    let _ = tx.send(MpvEvent::Closed).await;
}

fn client_message_arg<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    let args = value.get("args")?.as_array()?;
    (args.first()?.as_str()? == name)
        .then(|| args.get(1)?.as_str())
        .flatten()
}

fn subtitle_track_id(response: &Value, selection: &SubtitleSelection) -> Option<i64> {
    let tracks = response.get("data")?.as_array()?;
    tracks
        .iter()
        .find(|track| {
            track.get("type").and_then(Value::as_str) == Some("sub")
                && track.get("ff-index").and_then(Value::as_i64) == Some(selection.stream_index)
        })
        .or_else(|| {
            tracks
                .iter()
                .filter(|track| track.get("type").and_then(Value::as_str) == Some("sub"))
                .nth(selection.position)
        })
        .and_then(|track| track.get("id").and_then(Value::as_i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_commands() -> mpsc::Receiver<MpvCommand> {
        mpsc::channel(1).1
    }

    #[tokio::test]
    async fn late_connection_selects_subtitle_and_reports_loaded_only_once() {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            use super::*;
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
            for _ in 0..5 {
                lines.next_line().await.unwrap().unwrap();
            }
            write.write_all(b"{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":null}\n{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":0.0}\n").await.unwrap();
            assert!(matches!(rx.recv().await, Some(MpvEvent::Loaded(0))));
            assert!(matches!(rx.recv().await, Some(MpvEvent::Position(0.0))));
            let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["command"], serde_json::json!(["get_property", "track-list"]));
            write.write_all(b"{\"request_id\":4,\"error\":\"success\",\"data\":[{\"type\":\"sub\",\"ff-index\":7,\"id\":2}]}\n").await.unwrap();
            let command: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(command["command"], serde_json::json!(["set_property", "sid", 2]));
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
        for _ in 0..5 {
            lines.next_line().await.unwrap().unwrap();
        }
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
        for _ in 0..5 {
            lines.next_line().await.unwrap().unwrap();
        }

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
        for _ in 0..5 {
            lines.next_line().await.unwrap().unwrap();
        }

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
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            use super::*;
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
            for _ in 0..5 {
                lines.next_line().await.unwrap().unwrap();
            }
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
}
