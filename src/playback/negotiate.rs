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
    /// True when the starting item came from a fast-start query that did not
    /// request `Fields=Trickplay`; `report_loop` lazily checks the manifest in
    /// the background after `mpv` launches without fetching any tiles.
    pub trickplay_pending: bool,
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
    pub item_has_detail_fields: bool,
    pub tracks: TrackPreferences,
    pub resume_ticks: Option<i64>,
    pub resume: bool,
    pub auto_resume: bool,
    pub play_whole_series: bool,
}

#[derive(Clone, Debug)]
pub struct DeferredEpisodeQueue {
    pub series_id: String,
    pub season_id: Option<String>,
    pub start_item: BaseItemDto,
    pub play_whole_series: bool,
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
        self.deferred.is_some()
            || self
                .entries
                .iter()
                .any(|entry| entry.options.trickplay.is_some() || entry.options.trickplay_pending)
    }
}

/// Extract a valid resume position from an item's `UserData` (ignoring watched
/// items and zero/negative positions).
pub fn item_resume_ticks(item: &BaseItemDto) -> Option<i64> {
    let user_data = item.user_data.as_ref()?;
    if user_data.played == Some(true) {
        return None;
    }
    user_data.playback_position_ticks.filter(|&ticks| ticks > 0)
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
        .filter(|user_data| user_data.played != Some(true))
        .and_then(|user_data| user_data.playback_position_ticks)
        .filter(|&ticks| ticks > 0);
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
    let trickplay = select_trickplay(&item, decision.media_source.id.as_deref());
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
        trickplay,
        trickplay_pending: false,
    };
    Ok(PlaylistEntry { decision, options })
}

fn has_required_direct_fields(item: &BaseItemDto) -> bool {
    let has_id = item.id.as_deref().is_some_and(|id| !id.is_empty());
    let ty = item.item_type();
    has_id
        && !ty.is_empty()
        && (matches!(ty, "Series" | "Season")
            || item.name.as_deref().is_some_and(|n| !n.is_empty()))
}

pub async fn prepare_item_playback(
    api: &Api,
    request: PlaybackRequest,
) -> Result<PreparedPlayback> {
    let (session, generation) = api.snapshot_with_generation();
    prepare_item_playback_with(api, &session, generation, request).await
}

pub async fn prepare_item_playback_with(
    api: &Api,
    session: &Session,
    generation: u64,
    request: PlaybackRequest,
) -> Result<PreparedPlayback> {
    let mut fetched_trickplay = request.item_has_detail_fields;
    let mut item = match request.item.clone() {
        Some(item) if has_required_direct_fields(&item) => item,
        _ => {
            fetched_trickplay = true;
            api.item_with(
                session,
                generation,
                &request.item_id,
                crate::api::FIELD_DETAIL,
            )
            .await?
        }
    };
    fetched_trickplay |= item.trickplay_loaded || item.trickplay.is_some();

    if matches!(item.item_type(), "Series" | "Season") {
        let id = item
            .id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| request.item_id.clone());
        let is_series = item.item_type() == "Series";
        let mut ep = if is_series {
            match api
                .next_up_for_series_with(session, generation, &id, 1)
                .await?
                .into_iter()
                .find(|ep| ep.series_id.as_deref().is_none_or(|s| s == id))
            {
                Some(ep) => ep,
                None => api
                    .first_episode_with(session, generation, &id, true, false)
                    .await?
                    .context("no playable episodes found for this series")?,
            }
        } else {
            match api
                .first_episode_with(session, generation, &id, false, true)
                .await?
            {
                Some(ep) => ep,
                None => api
                    .first_episode_with(session, generation, &id, false, false)
                    .await?
                    .context("no playable episodes found for this season")?,
            }
        };
        if is_series && ep.series_id.as_deref().is_none_or(str::is_empty) {
            ep.series_id = Some(id);
        } else if !is_series {
            if ep.season_id.as_deref().is_none_or(str::is_empty) {
                ep.season_id = Some(id);
            }
            if ep.series_id.as_deref().is_none_or(str::is_empty) {
                ep.series_id = item.series_id.clone();
            }
        }
        if ep.type_field.as_deref().is_none_or(str::is_empty) {
            ep.type_field = Some("Episode".into());
        }
        item = ep;
        fetched_trickplay = true;
    }

    let (resume_ticks, use_negotiated_resume) = if request.auto_resume {
        let ticks = item_resume_ticks(&item);
        (ticks, ticks.is_some() || item.user_data.is_none())
    } else {
        (
            request.resume.then_some(request.resume_ticks).flatten(),
            request.resume,
        )
    };
    let _is_episode = item.item_type() == "Episode";
    let _episode_id = item.id.clone().unwrap_or_else(|| request.item_id.clone());
    let (_series_id, _season_id) = (item.series_id.clone(), item.season_id.clone());

    let is_episode = item.item_type() == "Episode";
    let series_id = item.series_id.clone().filter(|id| !id.is_empty());
    let season_id = item.season_id.clone().filter(|id| !id.is_empty());
    let item_for_deferred = item.clone();
    let mut entry = prepare_playlist_entry_with(
        api,
        session,
        generation,
        item,
        &request.tracks,
        resume_ticks,
        use_negotiated_resume,
    )
    .await?;
    entry.options.trickplay_pending = entry.options.trickplay.is_none() && !fetched_trickplay;

    Ok(PreparedPlayback {
        entries: vec![entry],
        start_index: 0,
        start_entry_id: 0,
        deferred: is_episode
            .then(|| {
                series_id.map(|series_id| DeferredEpisodeQueue {
                    series_id,
                    season_id: (!request.play_whole_series).then_some(season_id).flatten(),
                    start_item: item_for_deferred,
                    play_whole_series: request.play_whole_series,
                    tracks: TrackPreferences {
                        external_subtitle_url: None,
                        ..request.tracks.clone()
                    },
                })
            })
            .flatten(),
    })
}

pub(crate) fn sort_episodes_around(
    mut episodes: Vec<BaseItemDto>,
    start_item: BaseItemDto,
    play_whole_series: bool,
) -> (Vec<BaseItemDto>, usize) {
    let current_id = start_item.id.as_deref().unwrap_or_default().to_string();
    let sort_key = |ep: &BaseItemDto| {
        if play_whole_series {
            (
                ep.parent_index_number.unwrap_or(i64::MAX),
                ep.index_number.unwrap_or(i64::MAX),
            )
        } else {
            (0, ep.index_number.unwrap_or(i64::MAX))
        }
    };
    episodes.sort_by_key(sort_key);
    if let Some(cur) = episodes
        .iter_mut()
        .find(|ep| ep.id.as_deref() == Some(current_id.as_str()))
    {
        *cur = start_item;
    } else {
        episodes.push(start_item);
        episodes.sort_by_key(sort_key);
    }
    let start_pos = episodes
        .iter()
        .position(|ep| ep.id.as_deref() == Some(current_id.as_str()))
        .unwrap_or(0);
    (episodes, start_pos)
}

pub async fn prepare_episode_playlist(
    api: &Api,
    item: BaseItemDto,
    request: &PlaybackRequest,
) -> Result<PreparedPlayback> {
    let series_id = item
        .series_id
        .as_deref()
        .context("episode has no series ID")?
        .to_string();
    let season_id = if request.play_whole_series {
        None
    } else {
        Some(
            item.season_id
                .as_deref()
                .context("episode has no season ID")?
                .to_string(),
        )
    };
    let _ = item.id.as_deref().context("episode has no ID")?;

    let start_item = item.clone();
    let resume_ticks = request.resume.then_some(request.resume_ticks).flatten();
    let (session, generation) = api.snapshot_with_generation();
    let start_entry = prepare_playlist_entry_with(
        api,
        &session,
        generation,
        item,
        &request.tracks,
        resume_ticks,
        request.resume,
    )
    .await?;

    Ok(PreparedPlayback {
        entries: vec![start_entry],
        start_index: 0,
        start_entry_id: 0,
        deferred: Some(DeferredEpisodeQueue {
            series_id,
            season_id,
            start_item,
            play_whole_series: request.play_whole_series,
            tracks: TrackPreferences {
                aid: request.tracks.aid,
                sid: request.tracks.sid,
                subtitle_off: request.tracks.subtitle_off,
                external_subtitle_url: None,
            },
        }),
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
        dto.trickplay = Some(Box::new(trickplay));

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
    async fn prepare_episode_playlist_negotiates_only_start_upfront_without_blocking_on_siblings() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Expect ONLY 1 upfront request: POST PlaybackInfo for ep-2.
            // Neither GET Episodes nor redundant GET Fields=Trickplay may block startup.
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            let line = request.lines().next().unwrap();
            assert!(
                line.starts_with("POST /Items/ep-2/PlaybackInfo"),
                "expected single upfront PlaybackInfo request, got: {line}"
            );
            respond_json(
                &mut socket,
                r#"{"PlaySessionId":"s2","UserData":{"PlaybackPositionTicks":90000000},"MediaSources":[{"Id":"src-2","SupportsDirectPlay":true}]}"#,
            )
            .await;
            // Ensure no second request arrives.
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "unexpected extra HTTP request during episode startup"
            );
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("fixture-token".into());
        api.set_session(session.clone());
        let gen = api.generation();

        let ep2 = BaseItemDto {
            id: Some("ep-2".into()),
            name: Some("Two".into()),
            type_field: Some("Episode".into()),
            series_id: Some("series-1".into()),
            season_id: Some("season-1".into()),
            series_name: Some("Show".into()),
            index_number: Some(2),
            trickplay: None,
            ..Default::default()
        };

        let prepared = prepare_item_playback_with(
            &api,
            &session,
            gen,
            PlaybackRequest {
                item_id: "ep-2".into(),
                item: Some(ep2),
                item_has_detail_fields: true,
                tracks: TrackPreferences {
                    aid: Some(1),
                    sid: Some(2),
                    subtitle_off: false,
                    external_subtitle_url: Some("/Subs/start.vtt".into()),
                },
                resume_ticks: Some(77_000_000),
                resume: true,
                auto_resume: false,
                play_whole_series: false,
            },
        )
        .await
        .unwrap();

        assert_eq!(prepared.start_index, 0);
        assert_eq!(prepared.start_entry_id, 0);
        assert_eq!(prepared.entries.len(), 1);
        assert_eq!(prepared.entries[0].options.item_id, "ep-2");
        assert_eq!(prepared.entries[0].options.resume_ticks, Some(77_000_000));
        assert_eq!(prepared.entries[0].options.title, "Show  ·  E02  ·  Two");
        assert!(prepared.has_any_trickplay());

        let deferred = prepared.deferred.expect("deferred queue must exist");
        assert_eq!(deferred.series_id, "series-1");
        assert_eq!(deferred.season_id.as_deref(), Some("season-1"));
        assert_eq!(deferred.start_item.id.as_deref(), Some("ep-2"));
        assert!(!deferred.play_whole_series);
        assert_eq!(deferred.tracks.aid, Some(1));
        assert_eq!(deferred.tracks.sid, Some(2));
        assert!(deferred.tracks.external_subtitle_url.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn prepare_item_playback_only_fetches_trickplay_when_detail_fields_missing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Case 1 (item: None): GET FIELD_DETAIL + POST PlaybackInfo (no redundant Trickplay).
            // Case 2 (summary item without detail fields): GET Fields=Trickplay + POST PlaybackInfo.
            for expected in [
                "GET /Users/user-a/Items/m1?",
                "POST /Items/m1/PlaybackInfo",
                "POST /Items/m2/PlaybackInfo",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut socket).await;
                let line = req.lines().next().unwrap();
                assert!(
                    line.starts_with(expected),
                    "expected {expected}, got {line}"
                );
                let body = if line.contains("/Items/m1?") {
                    r#"{"Id":"m1","Name":"M1","Type":"Movie"}"#
                } else if line.contains("/m1/") {
                    r#"{"PlaySessionId":"p1","MediaSources":[{"Id":"s1","SupportsDirectPlay":true}]}"#
                } else {
                    r#"{"PlaySessionId":"p2","MediaSources":[{"Id":"s2","SupportsDirectPlay":true}]}"#
                };
                respond_json(&mut socket, body).await;
            }
        });

        let (api, _) = Api::new(Client::new(&base, "device".into()));
        let mut session = api.snapshot();
        session.user_id = Some("user-a".into());
        session.token = Some("fixture-token".into());
        api.set_session(session);

        let p1 = prepare_item_playback(
            &api,
            PlaybackRequest {
                item_id: "m1".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(p1.entries[0].options.trickplay.is_none());

        let p2 = prepare_item_playback(
            &api,
            PlaybackRequest {
                item_id: "m2".into(),
                item: Some(BaseItemDto {
                    id: Some("m2".into()),
                    name: Some("M2".into()),
                    type_field: Some("Movie".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(p2.entries[0].options.trickplay.is_none());
        assert!(p2.entries[0].options.trickplay_pending);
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
