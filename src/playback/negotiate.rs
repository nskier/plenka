use anyhow::{Context, Result};

use crate::api::{models::*, Api, Session};

use super::ipc;

pub const PLAY_DIRECT: &str = "DirectPlay";
pub const PLAY_DIRECT_STREAM: &str = "DirectStream";
pub const PLAY_TRANSCODE: &str = "Transcode";

pub type TrickplaySelection = TrickplayInfo;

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

/// Per-entry options passed to mpv and Jellyfin session reporting.
#[derive(Clone, Debug)]
pub struct PlayOptions {
    pub item_id: String,
    pub media_source_id: String,
    pub title: String,
    pub aid: Option<i64>,
    pub sid: Option<i64>,
    pub subtitle_off: bool,
    pub external_subtitles: Vec<ExternalSubtitle>,
    pub resume_ticks: Option<i64>,
    pub play_method: String,
    pub play_session_id: Option<String>,
    pub trickplay: Option<TrickplayInfo>,
}

#[derive(Clone, Debug)]
pub struct PlaylistEntry {
    pub decision: StreamDecision,
    pub options: PlayOptions,
}

#[derive(Clone, Debug, Default)]
pub struct TrackPreferences {
    pub aid: Option<i64>,
    pub sid: Option<i64>,
    pub subtitle_off: bool,
    pub external_subtitle_url: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PlaybackRequest {
    pub item_id: String,
    pub item: Option<BaseItemDto>,
    pub tracks: TrackPreferences,
    pub resume_ticks: Option<i64>,
    pub resume: bool,
    pub play_whole_series: bool,
}

#[derive(Clone, Debug)]
pub struct PendingPlaylistEpisode {
    pub entry_id: usize,
    pub item: BaseItemDto,
}

#[derive(Clone, Debug)]
pub struct DeferredEpisodeQueue {
    pub before: Vec<PendingPlaylistEpisode>,
    pub after: Vec<PendingPlaylistEpisode>,
    pub tracks: TrackPreferences,
}

#[derive(Clone, Debug)]
pub struct PreparedPlayback {
    pub entries: Vec<PlaylistEntry>,
    pub start_index: usize,
    pub start_entry_id: usize,
    pub deferred: Option<DeferredEpisodeQueue>,
}

impl PreparedPlayback {
    pub fn has_any_trickplay(&self) -> bool {
        if self
            .entries
            .iter()
            .any(|entry| entry.options.trickplay.is_some())
        {
            return true;
        }
        self.deferred.as_ref().is_some_and(|deferred| {
            deferred
                .before
                .iter()
                .chain(deferred.after.iter())
                .any(|pending| {
                    pending
                        .item
                        .trickplay
                        .as_ref()
                        .is_some_and(|by_source| !by_source.is_empty())
                })
        })
    }
}

/// Pick the highest-quality media source, preferring direct-play capability.
pub fn best_media_source(sources: &[MediaSourceInfo]) -> Option<&MediaSourceInfo> {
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
            prio + bitrate / 1000
        })
        .or_else(|| sources.first())
}

/// Negotiate the best playback URL for an item (direct play, direct stream, or transcode).
pub async fn negotiate(
    api: &Api,
    item: &BaseItemDto,
    audio_stream_index: Option<i64>,
    subtitle_stream_index: Option<i64>,
    subtitle_off: bool,
) -> Result<StreamDecision> {
    let (session, generation) = api.snapshot_with_generation();
    negotiate_with(
        api,
        &session,
        generation,
        item,
        audio_stream_index,
        subtitle_stream_index,
        subtitle_off,
    )
    .await
}

/// Session-pinned variant of [`negotiate`] for background playlist preparation.
pub async fn negotiate_with(
    api: &Api,
    session: &Session,
    generation: u64,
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
        .playback_info_with(
            session,
            generation,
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
    let mut decision = stream_decision_with_session(
        session,
        item,
        src,
        method,
        is_direct_play,
        play_session_id.as_deref(),
    );
    if !can_direct {
        let transcode_url = src
            .transcoding_url
            .clone()
            .context("server offered no transcode URL")?;
        decision.url = Api::sanitize_server_url_for(session, &transcode_url)?;
        decision.play_method = PLAY_TRANSCODE.to_string();
    }
    decision.play_session_id = play_session_id;
    decision.resumable_ticks = resumable_ticks;
    Ok(decision)
}

pub fn stream_decision(
    api: &Api,
    item: &BaseItemDto,
    src: &MediaSourceInfo,
    play_method: &str,
    static_stream: bool,
) -> StreamDecision {
    let session = api.snapshot();
    stream_decision_for(&session, item, src, play_method, static_stream)
}

pub fn stream_decision_for(
    session: &Session,
    item: &BaseItemDto,
    src: &MediaSourceInfo,
    play_method: &str,
    static_stream: bool,
) -> StreamDecision {
    stream_decision_with_session(session, item, src, play_method, static_stream, None)
}

fn stream_decision_with_session(
    session: &Session,
    item: &BaseItemDto,
    src: &MediaSourceInfo,
    play_method: &str,
    static_stream: bool,
    play_session_id: Option<&str>,
) -> StreamDecision {
    let item_id = crate::api::encode_path_segment(item.id.as_deref().unwrap_or_default());
    let src_id = src.id.as_deref().unwrap_or_default();
    let base = session.url(&format!("/Videos/{item_id}/stream"));
    let url = reqwest::Url::parse(&base)
        .map(|mut parsed| {
            {
                let mut pairs = parsed.query_pairs_mut();
                pairs.append_pair("static", if static_stream { "true" } else { "false" });
                pairs.append_pair("MediaSourceId", src_id);
                if let Some(live) = src.live_stream_id.as_deref().filter(|id| !id.is_empty()) {
                    pairs.append_pair("LiveStreamId", live);
                }
                if let Some(psid) = play_session_id.filter(|id| !id.is_empty()) {
                    pairs.append_pair("PlaySessionId", psid);
                }
            }
            parsed.to_string()
        })
        .unwrap_or_else(|_| format!("{base}?static={static_stream}&MediaSourceId={src_id}"));
    StreamDecision {
        url,
        media_source: src.clone(),
        play_method: play_method.to_string(),
        play_session_id: play_session_id.map(str::to_string),
        resumable_ticks: None,
    }
}

fn embedded_track_selection(
    source: &MediaSourceInfo,
    stream_type: &str,
    selected_stream_index: Option<i64>,
) -> Option<ipc::TrackSelection> {
    let stream_index = selected_stream_index?;
    let position = source
        .media_streams
        .as_deref()?
        .iter()
        .filter(|stream| {
            stream.stream_type == stream_type
                && stream.delivery_method.as_deref() != Some("External")
                && stream.is_external != Some(true)
        })
        .position(|stream| stream.index == Some(stream_index))?;
    Some(ipc::TrackSelection {
        stream_index,
        position,
    })
}

pub fn subtitle_selection(
    source: &MediaSourceInfo,
    selected_stream_index: Option<i64>,
) -> Option<ipc::SubtitleSelection> {
    embedded_track_selection(source, "Subtitle", selected_stream_index)
}

pub fn audio_selection(
    source: &MediaSourceInfo,
    selected_stream_index: Option<i64>,
) -> Option<ipc::TrackSelection> {
    embedded_track_selection(source, "Audio", selected_stream_index)
}

pub(crate) fn build_ipc_config(entry: &PlaylistEntry, use_ipc_resume: bool) -> ipc::PlaylistConfig {
    let allow_embedded_tracks = entry.decision.play_method != PLAY_TRANSCODE;
    // External subtitles are delivered separately from the video stream (even
    // during HLS transcodes when Jellyfin chooses DeliveryMethod=External
    // instead of burning them in). Burned-in subtitles (DeliveryMethod=Encode)
    // are excluded during resolution in `resolve_external_subtitles_for`.
    let external_subtitles = entry.options.external_subtitles.clone();
    let selected_external = external_subtitles.iter().any(|subtitle| subtitle.selected);
    let audio = allow_embedded_tracks
        .then(|| audio_selection(&entry.decision.media_source, entry.options.aid))
        .flatten();
    let subtitle = (allow_embedded_tracks && !entry.options.subtitle_off && !selected_external)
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
}

pub fn select_trickplay(
    item: &BaseItemDto,
    media_source_id: Option<&str>,
) -> Option<TrickplayInfo> {
    let by_width = item.trickplay.as_ref()?.get(media_source_id?)?;
    let width = by_width
        .keys()
        .filter_map(|width| width.parse::<i64>().ok())
        .min_by_key(|width| (width - 320).abs())?;
    by_width
        .get(&width.to_string())
        .filter(|info| {
            info.width.unwrap_or(0) > 0
                && info.height.unwrap_or(0) > 0
                && info.interval.unwrap_or(0) > 0
                && info.tile_width.unwrap_or(0) > 0
                && info.tile_height.unwrap_or(0) > 0
                && (info.thumbnail_count.unwrap_or(0) > 0 || info.tile_count.unwrap_or(0) > 0)
        })
        .cloned()
}

pub fn resolve_external_subtitles(
    api: &Api,
    source: &MediaSourceInfo,
    selected_index: Option<i64>,
    fallback: Option<&str>,
) -> Result<Vec<ExternalSubtitle>> {
    let session = api.snapshot();
    resolve_external_subtitles_for(&session, source, selected_index, fallback)
}

pub fn resolve_external_subtitles_for(
    session: &Session,
    source: &MediaSourceInfo,
    selected_index: Option<i64>,
    fallback: Option<&str>,
) -> Result<Vec<ExternalSubtitle>> {
    let streams = source.media_streams.as_deref().unwrap_or_default();
    let mut subtitles = streams
        .iter()
        .filter(|s| {
            s.stream_type == "Subtitle"
                && (s.delivery_method.as_deref() == Some("External")
                    || (s.delivery_method.is_none() && s.is_external == Some(true)))
        })
        .filter_map(|s| {
            s.delivery_url.as_ref().map(|url| {
                Ok(ExternalSubtitle {
                    url: Api::sanitize_server_url_for(session, url)?,
                    title: s.display_label(),
                    selected: s.index == selected_index,
                })
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let handled_non_external = selected_index.is_some_and(|idx| {
        streams.iter().any(|s| {
            s.stream_type == "Subtitle"
                && s.index == Some(idx)
                && matches!(
                    s.delivery_method.as_deref(),
                    Some("Encode" | "Embed" | "Hls" | "Drop")
                )
        })
    });
    if !subtitles.iter().any(|s| s.selected) && !handled_non_external {
        if let Some(url) = fallback {
            subtitles.push(ExternalSubtitle {
                url: Api::sanitize_server_url_for(session, url)?,
                title: "Subtitle".to_string(),
                selected: true,
            });
        }
    }
    Ok(subtitles)
}

fn episode_label(item: &BaseItemDto) -> String {
    let season = item
        .parent_index_number
        .map(|s| format!("S{s}"))
        .unwrap_or_default();
    let number = item
        .index_number
        .map(|e| format!("E{e:02}"))
        .unwrap_or_default();
    format!("{season}{number}")
}

pub fn item_display_title(item: &BaseItemDto) -> String {
    if item.item_type() == "Episode" {
        let series = item.series_name.clone().unwrap_or_default();
        let ep = episode_label(item);
        let name = item.name.clone().unwrap_or_default();
        if series.is_empty() {
            format!("{ep}  ·  {name}")
        } else {
            format!("{series}  ·  {ep}  ·  {name}")
        }
    } else {
        item.name.clone().unwrap_or_default()
    }
}

pub async fn prepare_playlist_entry(
    api: &Api,
    item: BaseItemDto,
    tracks: &TrackPreferences,
    resume_ticks: Option<i64>,
    use_negotiated_resume: bool,
) -> Result<PlaylistEntry> {
    let (session, generation) = api.snapshot_with_generation();
    prepare_playlist_entry_with(
        api,
        &session,
        generation,
        item,
        tracks,
        resume_ticks,
        use_negotiated_resume,
    )
    .await
}

pub async fn prepare_playlist_entry_with(
    api: &Api,
    session: &Session,
    generation: u64,
    item: BaseItemDto,
    tracks: &TrackPreferences,
    resume_ticks: Option<i64>,
    use_negotiated_resume: bool,
) -> Result<PlaylistEntry> {
    let decision = negotiate_with(
        api,
        session,
        generation,
        &item,
        tracks.aid,
        tracks.sid,
        tracks.subtitle_off,
    )
    .await?;
    let external_subtitles = resolve_external_subtitles_for(
        session,
        &decision.media_source,
        (!tracks.subtitle_off).then_some(tracks.sid).flatten(),
        (!tracks.subtitle_off)
            .then_some(tracks.external_subtitle_url.as_deref())
            .flatten(),
    )?;
    let effective_resume_ticks = if use_negotiated_resume {
        resume_ticks.or(decision.resumable_ticks)
    } else {
        None
    };
    let options = PlayOptions {
        item_id: item.id.clone().unwrap_or_default(),
        media_source_id: decision.media_source.id.clone().unwrap_or_default(),
        title: item_display_title(&item),
        aid: tracks.aid,
        sid: tracks.sid,
        subtitle_off: tracks.subtitle_off,
        external_subtitles,
        resume_ticks: effective_resume_ticks,
        play_method: decision.play_method.clone(),
        play_session_id: decision.play_session_id.clone(),
        trickplay: select_trickplay(&item, decision.media_source.id.as_deref()),
    };
    Ok(PlaylistEntry { decision, options })
}

pub async fn prepare_item_playback(
    api: &Api,
    request: PlaybackRequest,
) -> Result<PreparedPlayback> {
    let mut item = match request.item.clone() {
        Some(item) => item,
        None => api.item(&request.item_id, crate::api::FIELD_DETAIL).await?,
    };
    if item.trickplay.is_none() {
        let lookup_id = item.id.as_deref().unwrap_or(&request.item_id);
        item.trickplay = api
            .item(lookup_id, "Trickplay")
            .await
            .ok()
            .and_then(|fetched| fetched.trickplay);
    }

    if item.item_type() == "Episode" {
        return prepare_episode_playlist(api, item, &request).await;
    }

    let entry = prepare_playlist_entry(
        api,
        item,
        &request.tracks,
        request.resume.then_some(request.resume_ticks).flatten(),
        request.resume,
    )
    .await?;
    Ok(PreparedPlayback {
        entries: vec![entry],
        start_index: 0,
        start_entry_id: 0,
        deferred: None,
    })
}

pub async fn prepare_episode_playlist(
    api: &Api,
    item: BaseItemDto,
    request: &PlaybackRequest,
) -> Result<PreparedPlayback> {
    let series_id = item
        .series_id
        .as_deref()
        .context("episode has no series ID")?;
    let season_id = item.season_id.as_deref();
    let current_id = item.id.as_deref().context("episode has no ID")?.to_string();
    let whole_series = request.play_whole_series;
    let mut episodes = if whole_series {
        api.episodes_for_playback(series_id, None).await?
    } else {
        let season_id = season_id.context("episode has no season ID")?;
        api.episodes_for_playback(series_id, Some(season_id))
            .await?
    };

    let sort_key = |episode: &BaseItemDto| {
        if whole_series {
            (
                episode.parent_index_number.unwrap_or(i64::MAX),
                episode.index_number.unwrap_or(i64::MAX),
            )
        } else {
            (0, episode.index_number.unwrap_or(i64::MAX))
        }
    };
    episodes.sort_by_key(sort_key);
    if let Some(current) = episodes
        .iter_mut()
        .find(|episode| episode.id.as_deref() == Some(&current_id))
    {
        *current = item;
    } else {
        episodes.push(item);
        episodes.sort_by_key(sort_key);
    }

    let start_pos = episodes
        .iter()
        .position(|episode| episode.id.as_deref() == Some(&current_id))
        .context("selected episode is missing from season")?;

    // Negotiate ONLY the starting episode upfront so mpv launches immediately
    // even on 100+ episode whole-series queues; remaining episodes negotiate in
    // the background and attach over persistent IPC.
    let mut before = Vec::with_capacity(start_pos);
    let mut after = Vec::with_capacity(episodes.len().saturating_sub(start_pos + 1));
    let mut start_episode = None;
    for (entry_id, episode) in episodes.into_iter().enumerate() {
        if entry_id < start_pos {
            before.push(PendingPlaylistEpisode {
                entry_id,
                item: episode,
            });
        } else if entry_id == start_pos {
            start_episode = Some(episode);
        } else {
            after.push(PendingPlaylistEpisode {
                entry_id,
                item: episode,
            });
        }
    }

    let start_episode = start_episode.context("selected episode is missing from season")?;
    let resume_ticks = request.resume.then_some(request.resume_ticks).flatten();
    let start_entry = prepare_playlist_entry(
        api,
        start_episode,
        &request.tracks,
        resume_ticks,
        request.resume,
    )
    .await?;

    let deferred = (!before.is_empty() || !after.is_empty()).then_some(DeferredEpisodeQueue {
        before,
        after,
        tracks: TrackPreferences {
            aid: request.tracks.aid,
            sid: request.tracks.sid,
            subtitle_off: request.tracks.subtitle_off,
            external_subtitle_url: None,
        },
    });

    Ok(PreparedPlayback {
        entries: vec![start_entry],
        start_index: 0,
        start_entry_id: start_pos,
        deferred,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Client;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_http_request(socket: &mut TcpStream) -> String {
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
    fn audio_and_subtitle_selection_distinguishes_embedded_and_external_tracks() {
        let source = MediaSourceInfo {
            media_streams: Some(vec![
                MediaStream {
                    stream_type: "Video".into(),
                    index: Some(0),
                    ..Default::default()
                },
                MediaStream {
                    stream_type: "Audio".into(),
                    index: Some(1),
                    ..Default::default()
                },
                MediaStream {
                    stream_type: "Audio".into(),
                    index: Some(4),
                    ..Default::default()
                },
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: Some(2),
                    is_external: Some(true),
                    delivery_method: Some("External".into()),
                    ..Default::default()
                },
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: Some(5),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let audio = audio_selection(&source, Some(4)).unwrap();
        assert_eq!(audio.stream_index, 4);
        assert_eq!(audio.position, 1);

        let sub = subtitle_selection(&source, Some(5)).unwrap();
        assert_eq!(sub.stream_index, 5);
        assert_eq!(sub.position, 0);
        assert!(subtitle_selection(&source, Some(2)).is_none());
    }

    #[test]
    fn select_trickplay_picks_closest_width_and_rejects_invalid_manifests() {
        let mut by_width = HashMap::new();
        by_width.insert(
            "160".to_string(),
            TrickplayInfo {
                width: Some(160),
                height: Some(90),
                interval: Some(10_000),
                tile_width: Some(10),
                tile_height: Some(10),
                tile_count: Some(1),
                thumbnail_count: Some(10),
                bandwidth: None,
            },
        );
        by_width.insert(
            "320".to_string(),
            TrickplayInfo {
                width: Some(320),
                height: Some(180),
                interval: Some(10_000),
                tile_width: Some(10),
                tile_height: Some(10),
                tile_count: Some(1),
                thumbnail_count: Some(10),
                bandwidth: None,
            },
        );
        by_width.insert(
            "300".to_string(),
            TrickplayInfo {
                width: Some(300),
                height: Some(168),
                interval: Some(0),
                tile_width: Some(10),
                tile_height: Some(10),
                tile_count: Some(1),
                thumbnail_count: Some(10),
                bandwidth: None,
            },
        );
        let mut trickplay = HashMap::new();
        trickplay.insert("source-1".to_string(), by_width);
        let mut dto = item();
        dto.trickplay = Some(trickplay);

        let selected = select_trickplay(&dto, Some("source-1")).unwrap();
        assert_eq!(selected.width, Some(320));

        dto.trickplay
            .as_mut()
            .unwrap()
            .get_mut("source-1")
            .unwrap()
            .remove("320");
        dto.trickplay
            .as_mut()
            .unwrap()
            .get_mut("source-1")
            .unwrap()
            .remove("160");
        assert!(select_trickplay(&dto, Some("source-1")).is_none());
    }

    #[test]
    fn resolve_external_subtitles_sanitizes_and_applies_fallback() {
        let source = MediaSourceInfo {
            media_streams: Some(vec![MediaStream {
                stream_type: "Subtitle".into(),
                index: Some(7),
                is_external: Some(true),
                delivery_method: Some("External".into()),
                delivery_url: Some("/Videos/item/Subtitles/7/Stream.vtt?ApiKey=leak".into()),
                display_title: Some("English".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let subs =
            resolve_external_subtitles(&api(), &source, None, Some("/Subs/extra.srt")).unwrap();
        assert_eq!(subs.len(), 2);
        assert!(!subs[0].url.contains("ApiKey"));
        assert!(!subs[0].selected);
        assert!(subs[1].selected);
        assert_eq!(subs[1].url, "https://example.test/Subs/extra.srt");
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
            for codec in [
                "srt", "subrip", "webvtt", "tx3g", "mov_text", "ass", "pgssub", "vobsub",
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let request = read_http_request(&mut socket).await;
                    let body: serde_json::Value =
                        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                    assert_eq!(body["SubtitleStreamIndex"], 7);
                    assert_eq!(body["MediaSourceId"], "source");
                    let subs = body["DeviceProfile"]["SubtitleProfiles"]
                        .as_array()
                        .unwrap();
                    assert!(subs
                        .iter()
                        .any(|profile| profile["Format"] == codec && profile["Method"] == "Embed"));
                    assert!(subs.iter().any(|profile| {
                        profile["Format"] == codec && profile["Method"] == "External"
                    }));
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
                assert!(decision.url.contains("PlaySessionId=selected-sub"));
                assert_eq!(decision.play_session_id.as_deref(), Some("selected-sub"));
                server.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn negotiation_and_ipc_config_handle_direct_play_direct_stream_and_hls_transcode() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for resp in [
                json!({"PlaySessionId":"ps-direct","MediaSources":[{"Id":"src-1","SupportsDirectPlay":true,"MediaStreams":[
                    {"Type":"Audio","Index":1},{"Type":"Audio","Index":4},
                    {"Type":"Subtitle","Index":6,"IsExternal":true,"DeliveryMethod":"External","DeliveryUrl":"/Videos/item/Subtitles/6/Stream.srt?ApiKey=leak","DisplayTitle":"English"}
                ]}]}),
                json!({"PlaySessionId":"ps-remux","MediaSources":[{"Id":"src-2","SupportsDirectPlay":false,"SupportsDirectStream":true,"MediaStreams":[
                    {"Type":"Audio","Index":2},{"Type":"Subtitle","Index":5}
                ]}]}),
                json!({"PlaySessionId":"ps-hls","MediaSources":[{"Id":"src-3","SupportsDirectPlay":false,"SupportsDirectStream":false,"TranscodingUrl":"/Videos/item/master.m3u8?PlaySessionId=ps-hls&ApiKey=secret","MediaStreams":[
                    {"Type":"Audio","Index":2},
                    {"Type":"Subtitle","Index":5,"DeliveryMethod":"External","DeliveryUrl":"/Videos/item/Subtitles/5/Stream.ass?ApiKey=secret","DisplayTitle":"Japanese"},
                    {"Type":"Subtitle","Index":8,"IsExternal":true,"DeliveryMethod":"Encode","DeliveryUrl":"/Videos/item/Subtitles/8/Stream.srt"}
                ]}]}),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut socket).await;
                respond_json(&mut socket, &resp.to_string()).await;
            }
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut s = api.snapshot();
        (s.user_id, s.token) = (Some("user-a".into()), Some("tok".into()));
        api.set_session(s.clone());
        let g = api.generation();

        let p1 = TrackPreferences {
            aid: Some(4),
            sid: Some(6),
            ..Default::default()
        };
        let d = prepare_playlist_entry_with(&api, &s, g, item(), &p1, None, false)
            .await
            .unwrap();
        let d_ipc = build_ipc_config(&d, false);
        assert_eq!(d.decision.play_method, PLAY_DIRECT);
        assert_eq!(
            d_ipc.audio,
            Some(ipc::TrackSelection {
                stream_index: 4,
                position: 1
            })
        );
        assert!(
            d.decision.url.contains("static=true")
                && d.decision.url.contains("PlaySessionId=ps-direct")
        );
        assert!(
            d_ipc.subtitle.is_none()
                && d_ipc.external_subtitles.len() == 1
                && !d_ipc.external_subtitles[0].url.contains("ApiKey")
        );

        let p2 = TrackPreferences {
            aid: Some(2),
            sid: Some(5),
            subtitle_off: true,
            external_subtitle_url: Some("/ignored.srt".into()),
        };
        let r = prepare_playlist_entry_with(&api, &s, g, item(), &p2, None, false)
            .await
            .unwrap();
        let r_ipc = build_ipc_config(&r, false);
        assert_eq!(r.decision.play_method, PLAY_DIRECT_STREAM);
        assert!(
            r.decision.url.contains("static=false")
                && r.decision.url.contains("PlaySessionId=ps-remux")
        );
        assert!(
            r_ipc.subtitle_off && r_ipc.subtitle.is_none() && r_ipc.external_subtitles.is_empty()
        );

        let p3 = TrackPreferences {
            aid: Some(2),
            sid: Some(5),
            ..Default::default()
        };
        let t = prepare_playlist_entry_with(&api, &s, g, item(), &p3, None, false)
            .await
            .unwrap();
        let t_ipc = build_ipc_config(&t, false);
        assert_eq!(t.decision.play_method, PLAY_TRANSCODE);
        assert!(t.decision.url.contains("/master.m3u8") && !t.decision.url.contains("ApiKey"));
        assert!(
            t_ipc.audio.is_none()
                && t_ipc.subtitle.is_none()
                && t_ipc.external_subtitles.len() == 1
        );
        assert!(
            t_ipc.external_subtitles[0].selected
                && !t_ipc.external_subtitles[0].url.contains("ApiKey")
        );
        server.await.unwrap();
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
    async fn prepare_episode_playlist_negotiates_only_start_upfront_and_defers_rest() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Expect ONLY 2 requests: 1 episodes GET + 1 PlaybackInfo POST for ep-2.
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await;
                let line = request.lines().next().unwrap();
                if line.starts_with("GET /Shows/series-1/Episodes") {
                    respond_json(
                        &mut socket,
                        &json!({
                            "Items": [
                                {"Id": "ep-3", "Name": "Three", "Type": "Episode", "SeriesId": "series-1", "SeasonId": "season-1", "SeriesName": "Show", "IndexNumber": 3},
                                {"Id": "ep-2", "Name": "Two", "Type": "Episode", "SeriesId": "series-1", "SeasonId": "season-1", "SeriesName": "Show", "IndexNumber": 2},
                                {"Id": "ep-1", "Name": "One", "Type": "Episode", "SeriesId": "series-1", "SeasonId": "season-1", "SeriesName": "Show", "IndexNumber": 1}
                            ]
                        })
                        .to_string(),
                    )
                    .await;
                } else if line.contains("/Items/ep-2/PlaybackInfo") {
                    respond_json(
                        &mut socket,
                        r#"{"PlaySessionId":"s2","UserData":{"PlaybackPositionTicks":90000000},"MediaSources":[{"Id":"src-2","SupportsDirectPlay":true}]}"#,
                    )
                    .await;
                } else {
                    panic!("unexpected upfront request: {line}");
                }
            }
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("fixture-token".into());
        api.set_session(session);

        let ep2 = BaseItemDto {
            id: Some("ep-2".into()),
            name: Some("Two".into()),
            type_field: Some("Episode".into()),
            series_id: Some("series-1".into()),
            season_id: Some("season-1".into()),
            series_name: Some("Show".into()),
            index_number: Some(2),
            trickplay: Some(HashMap::new()),
            ..Default::default()
        };

        let prepared = prepare_item_playback(
            &api,
            PlaybackRequest {
                item_id: "ep-2".into(),
                item: Some(ep2),
                tracks: TrackPreferences {
                    aid: Some(1),
                    sid: Some(2),
                    subtitle_off: false,
                    external_subtitle_url: Some("/Subs/start.vtt".into()),
                },
                resume_ticks: Some(77_000_000),
                resume: true,
                play_whole_series: false,
            },
        )
        .await
        .unwrap();

        assert_eq!(prepared.start_index, 0);
        assert_eq!(prepared.start_entry_id, 1);
        assert_eq!(prepared.entries.len(), 1);
        assert_eq!(prepared.entries[0].options.item_id, "ep-2");
        assert_eq!(prepared.entries[0].options.resume_ticks, Some(77_000_000));
        assert_eq!(prepared.entries[0].options.title, "Show  ·  E02  ·  Two");

        let deferred = prepared.deferred.expect("deferred queue must exist");
        assert_eq!(deferred.before.len(), 1);
        assert_eq!(deferred.before[0].entry_id, 0);
        assert_eq!(deferred.before[0].item.id.as_deref(), Some("ep-1"));
        assert_eq!(deferred.after.len(), 1);
        assert_eq!(deferred.after[0].entry_id, 2);
        assert_eq!(deferred.after[0].item.id.as_deref(), Some("ep-3"));
        assert_eq!(deferred.tracks.aid, Some(1));
        assert_eq!(deferred.tracks.sid, Some(2));
        assert!(deferred.tracks.external_subtitle_url.is_none());
        server.await.unwrap();
    }
}

#[cfg(test)]
mod url_contract_tests {
    use super::resolve_external_subtitles;
    use crate::api::models::{MediaSourceInfo, MediaStream};
    use crate::api::{Api, Client};

    fn resolve(base: &str, path: &str) -> anyhow::Result<String> {
        let (api, _) = Api::new(Client::new(base, "test-device".into()));
        api.sanitize_server_url(path)
    }

    #[test]
    fn accepts_same_origin_and_preserves_query() {
        let url = "https://media.test/subtitles/1.vtt?format=vtt";
        assert_eq!(resolve("https://media.test", url).unwrap(), url);
    }

    #[test]
    fn resolves_relative_subtitle_under_server_prefix() {
        assert_eq!(
            resolve("https://media.test/jellyfin", "Videos/1/sub.vtt").unwrap(),
            "https://media.test/jellyfin/Videos/1/sub.vtt"
        );
    }

    #[test]
    fn uses_the_negotiated_external_subtitle_delivery_url() {
        let source = MediaSourceInfo {
            media_streams: Some(vec![
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: Some(7),
                    is_external: Some(true),
                    delivery_method: Some("External".into()),
                    delivery_url: Some("/Videos/item/Subtitles/7/Stream.vtt".into()),
                    ..Default::default()
                },
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: Some(8),
                    is_external: Some(true),
                    delivery_method: Some("External".into()),
                    delivery_url: Some("/Videos/item/Subtitles/8/Stream.vtt".into()),
                    display_title: Some("French SDH".into()),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let (api, _) = Api::new(Client::new("https://media.test", "test-device".into()));
        let subtitles = resolve_external_subtitles(&api, &source, Some(7), None).unwrap();
        assert_eq!(subtitles.len(), 2);
        assert_eq!(subtitles[0].title, "Track");
        assert!(subtitles[0].selected);
        assert_eq!(
            subtitles[0].url,
            "https://media.test/Videos/item/Subtitles/7/Stream.vtt"
        );
        assert_eq!(subtitles[1].title, "French SDH");
        assert!(!subtitles[1].selected);
    }

    #[test]
    fn accepts_explicit_default_https_port() {
        assert!(resolve("https://media.test", "https://media.test:443/sub.vtt").is_ok());
    }

    #[test]
    fn rejects_lookalike_hostname() {
        assert!(resolve(
            "https://media.test",
            "https://media.test.attacker.test/sub.vtt"
        )
        .is_err());
    }

    #[test]
    fn rejects_different_port() {
        assert!(resolve("https://media.test", "https://media.test:8443/sub.vtt").is_err());
    }

    #[test]
    fn rejects_userinfo_origin_confusion() {
        assert!(resolve(
            "https://media.test",
            "https://media.test@attacker.test/sub.vtt"
        )
        .is_err());
    }

    #[test]
    fn rejects_cross_origin_scheme_relative_url() {
        assert!(resolve("https://media.test", "//attacker.test/sub.vtt").is_err());
    }

    #[test]
    fn rejects_https_downgrade() {
        assert!(resolve("https://media.test", "http://media.test/sub.vtt").is_err());
    }

    #[test]
    fn never_forwards_token_query_parameters() {
        for key in ["api_key", "ApiKey", "AccessToken"] {
            let result = resolve(
                "https://media.test",
                &format!("https://media.test/sub.vtt?{key}=fixture-secret&format=vtt"),
            );
            match result {
                Ok(url) => {
                    assert!(!url.contains("fixture-secret"));
                    assert!(url.contains("format=vtt"));
                }
                Err(error) => assert!(!format!("{error:#}").contains("fixture-secret")),
            }
        }
    }
}
