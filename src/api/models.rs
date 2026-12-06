use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PublicInfo {
    #[serde(rename = "ServerName")]
    pub name: Option<String>,
    pub version: Option<String>,
    pub id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DiscoveredServer {
    pub id: Option<String>,
    pub name: Option<String>,
    pub address: Option<String>,
    pub endpoint_address: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct AuthenticationResult {
    pub user: Option<UserDto>,
    #[serde(rename = "AccessToken")]
    pub access_token: Option<String>,
    pub server_id: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QuickConnectResult {
    pub authenticated: bool,
    pub secret: Option<String>,
    pub code: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueryResult<T> {
    pub items: Option<Vec<T>>,
    #[serde(rename = "TotalRecordCount")]
    pub total_record_count: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserDto {
    pub name: Option<String>,
    pub id: Option<String>,
    pub server_id: Option<String>,
    #[serde(rename = "HasPassword")]
    pub has_password: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BaseItemDto {
    pub name: Option<String>,
    pub original_title: Option<String>,
    #[serde(rename = "ServerId")]
    pub server_id: Option<String>,
    pub id: Option<String>,
    pub etag: Option<String>,
    pub overview: Option<String>,
    pub genres: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub studios: Option<Vec<NameIdDto>>,
    #[serde(rename = "ParentId")]
    pub parent_id: Option<String>,
    #[serde(rename = "Type")]
    pub type_field: Option<String>,
    #[serde(rename = "CollectionType")]
    pub collection_type: Option<String>,
    #[serde(rename = "ProductionYear")]
    pub production_year: Option<i64>,
    #[serde(rename = "CommunityRating")]
    pub community_rating: Option<f64>,
    #[serde(rename = "OfficialRating")]
    pub official_rating: Option<String>,
    #[serde(rename = "PremiereDate")]
    pub premiere_date: Option<String>,
    #[serde(rename = "DateLastSaved")]
    pub date_last_saved: Option<String>,
    #[serde(rename = "RunTimeTicks")]
    pub run_time_ticks: Option<i64>,
    #[serde(rename = "PlayAccess")]
    pub play_access: Option<String>,
    #[serde(rename = "SeriesName")]
    pub series_name: Option<String>,
    #[serde(rename = "SeasonName")]
    pub season_name: Option<String>,
    #[serde(rename = "ParentIndexNumber")]
    pub parent_index_number: Option<i64>,
    #[serde(rename = "IndexNumber")]
    pub index_number: Option<i64>,
    #[serde(rename = "IndexNumberEnd")]
    pub index_number_end: Option<i64>,
    #[serde(rename = "ParentIndexNumberEnd")]
    pub parent_index_number_end: Option<i64>,
    #[serde(rename = "Container")]
    pub container: Option<String>,
    pub height: Option<i64>,
    pub width: Option<i64>,
    #[serde(rename = "PrimaryImageAspectRatio")]
    pub primary_image_aspect_ratio: Option<f64>,
    pub path: Option<String>,
    #[serde(rename = "ImageTags")]
    pub image_tags: Option<HashMap<String, String>>,
    pub backdrop_image_tags: Option<Vec<String>>,
    pub parent_backdrop_image_tags: Option<Vec<String>>,
    pub user_data: Option<UserDataDto>,
    pub media_sources: Option<Vec<MediaSourceInfo>>,
    pub media_streams: Option<Vec<MediaStream>>,
    pub chapters: Option<Vec<ChapterInfo>>,
    pub trickplay: Option<HashMap<String, HashMap<String, TrickplayInfo>>>,
    pub child_count: Option<i64>,
    #[serde(rename = "SeasonId")]
    pub season_id: Option<String>,
    #[serde(rename = "SeriesId")]
    pub series_id: Option<String>,
    pub is_folder: Option<bool>,
    pub remote_trailers: Option<Vec<MediaUrl>>,
    #[serde(rename = "ParentBackdropItemId")]
    pub parent_backdrop_item_id: Option<String>,
    #[serde(rename = "LocalTrailerCount")]
    pub local_trailer_count: Option<i64>,
    #[serde(rename = "SeriesCount")]
    pub series_count: Option<i64>,
    #[serde(rename = "MovieCount")]
    pub movie_count: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct NameIdDto {
    pub name: Option<String>,
    pub id: Option<String>,
}

impl BaseItemDto {
    /// The `Type` field is serialized under `Type`, but `Type` is a Rust
    /// keyword, so we store it as `type_field`.
    pub fn item_type(&self) -> &str {
        self.type_field.as_deref().unwrap_or("")
    }

    pub fn image_tag(&self, kind: &str) -> Option<String> {
        self.image_tags
            .as_ref()
            .and_then(|tags| tags.get(kind).cloned())
    }

    pub fn display_image_tag(&self) -> Option<String> {
        self.image_tag("Primary")
            .or_else(|| self.image_tag("Thumb"))
            .or_else(|| self.image_tag("Backdrop"))
    }

    /// Only video libraries and collections belong in this video player.
    /// Music, books, photos, playlists, and other non-video views are
    /// excluded from the app and from sync.
    pub fn is_video_library(&self) -> bool {
        match self
            .collection_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "unknown" | "mixed" | "folders" | "movies" | "tvshows" | "homevideos"
            | "musicvideos" | "trailers" | "boxsets" | "collections" => true,
            _ => false,
        }
    }
}

/// Item types synced and shelved for video libraries.
pub const VIDEO_LIBRARY_ITEM_TYPES: &[&str] = &[
    "Movie",
    "Series",
    "Episode",
    "Video",
    "MusicVideo",
    "BoxSet",
];

/// Top-level item types shown when browsing a video library.
pub const LIBRARY_BROWSE_ITEM_TYPES: &[&str] =
    &["Movie", "Series", "Video", "MusicVideo", "BoxSet"];

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserDataDto {
    pub played: Option<bool>,
    #[serde(rename = "PlaybackPositionTicks")]
    pub playback_position_ticks: Option<i64>,
    #[serde(rename = "PlayCount")]
    pub play_count: Option<i64>,
    #[serde(rename = "PlayedPercentage")]
    pub played_percentage: Option<f64>,
    #[serde(rename = "UnplayedItemCount")]
    pub unplayed_item_count: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaSourceInfo {
    pub id: Option<String>,
    pub name: Option<String>,
    pub path: Option<String>,
    #[serde(rename = "Protocol")]
    pub protocol: Option<String>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub bitrate: Option<i64>,
    #[serde(rename = "RunTimeTicks")]
    pub run_time_ticks: Option<i64>,
    #[serde(rename = "SupportsDirectPlay")]
    pub supports_direct_play: Option<bool>,
    #[serde(rename = "SupportsDirectStream")]
    pub supports_direct_stream: Option<bool>,
    #[serde(rename = "SupportsTranscoding")]
    pub supports_transcoding: Option<bool>,
    #[serde(rename = "TranscodingUrl")]
    pub transcoding_url: Option<String>,
    pub media_streams: Option<Vec<MediaStream>>,
    #[serde(rename = "DefaultAudioStreamIndex")]
    pub default_audio_stream_index: Option<i64>,
    #[serde(rename = "DefaultSubtitleStreamIndex")]
    pub default_subtitle_stream_index: Option<i64>,
    #[serde(rename = "LiveStreamId")]
    pub live_stream_id: Option<String>,
    pub video_type: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaStream {
    #[serde(rename = "Type")]
    pub stream_type: String,
    pub index: Option<i64>,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<i64>,
    pub bit_rate: Option<i64>,
    #[serde(rename = "IsDefault")]
    pub is_default: Option<bool>,
    #[serde(rename = "IsExternal")]
    pub is_external: Option<bool>,
    #[serde(rename = "IsForced")]
    pub is_forced: Option<bool>,
    #[serde(rename = "IsExternalUrl")]
    pub is_external_url: Option<bool>,
    #[serde(rename = "DeliveryMethod")]
    pub delivery_method: Option<String>,
    #[serde(rename = "DeliveryUrl")]
    pub delivery_url: Option<String>,
    #[serde(rename = "DisplayTitle")]
    pub display_title: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub is_analyzed: Option<bool>,
}

impl MediaStream {
    pub fn display_label(&self) -> String {
        if let Some(dt) = &self.display_title {
            if !dt.is_empty() {
                return dt.clone();
            }
        }
        let mut parts = vec![];
        if let Some(t) = &self.title {
            if !t.is_empty() {
                parts.push(t.clone());
            }
        }
        if let Some(l) = &self.language {
            if !l.is_empty() {
                parts.push(l.clone());
            }
        }
        if let Some(c) = &self.codec {
            if !c.is_empty() {
                parts.push(c.clone());
            }
        }
        if parts.is_empty() {
            "Track".to_string()
        } else {
            parts.join(" - ")
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChapterInfo {
    #[serde(rename = "StartPositionTicks")]
    pub start_position_ticks: Option<i64>,
    pub name: Option<String>,
    #[serde(rename = "ImageTag")]
    pub image_tag: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TrickplayInfo {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub interval: Option<i64>,
    #[serde(rename = "TileWidth")]
    pub tile_width: Option<i64>,
    #[serde(rename = "TileHeight")]
    pub tile_height: Option<i64>,
    #[serde(rename = "TileCount")]
    pub tile_count: Option<i64>,
    #[serde(rename = "ThumbnailCount")]
    pub thumbnail_count: Option<i64>,
    pub bandwidth: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaUrl {
    pub url: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackInfo {
    pub media_sources: Option<Vec<MediaSourceInfo>>,
    #[serde(rename = "PlaySessionId")]
    pub play_session_id: Option<String>,
    pub user_data: Option<UserDataDto>,
    pub item_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionInfoDto {
    #[serde(rename = "PlayState", default)]
    pub play_state: Option<serde_json::Value>,
    #[serde(rename = "AdditionalUsers", default)]
    pub additional_users: Option<Vec<serde_json::Value>>,
    #[serde(rename = "Capabilities")]
    pub capabilities: Option<serde_json::Value>,
    pub now_playing_item: Option<BaseItemDto>,
    #[serde(rename = "NowPlayingQueue")]
    pub now_playing_queue: Option<Vec<serde_json::Value>>,
    #[serde(rename = "LastPlaybackCheckIn")]
    pub last_playback_check_in: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jellyfin_item_fields() {
        let item: BaseItemDto = serde_json::from_value(serde_json::json!({
            "Id": "movie-1",
            "Name": "Example",
            "Type": "Movie",
            "UserData": {
                "Played": true,
                "PlaybackPositionTicks": 10000000
            },
            "MediaSources": [{
                "Id": "source-1",
                "SupportsDirectPlay": true
            }]
        }))
        .unwrap();

        assert_eq!(item.id.as_deref(), Some("movie-1"));
        assert_eq!(item.item_type(), "Movie");
        assert_eq!(item.user_data.unwrap().played, Some(true));
        assert_eq!(
            item.media_sources.unwrap()[0].id.as_deref(),
            Some("source-1")
        );
    }

    #[test]
    fn parses_authentication_result() {
        let result: AuthenticationResult = serde_json::from_value(serde_json::json!({
            "AccessToken": "token",
            "ServerId": "server",
            "User": { "Id": "user", "Name": "nick" }
        }))
        .unwrap();

        assert_eq!(result.access_token.as_deref(), Some("token"));
        assert_eq!(result.server_id.as_deref(), Some("server"));
        assert_eq!(result.user.unwrap().id.as_deref(), Some("user"));
    }

    #[test]
    fn parses_trickplay_manifest() {
        let item: BaseItemDto = serde_json::from_value(serde_json::json!({
            "Trickplay": {
                "source-1": {
                    "320": {
                        "Width": 320,
                        "Height": 180,
                        "Interval": 10000,
                        "TileWidth": 10,
                        "TileHeight": 10,
                        "TileCount": 2,
                        "ThumbnailCount": 123
                    }
                }
            }
        }))
        .unwrap();

        let info = &item.trickplay.unwrap()["source-1"]["320"];
        assert_eq!(info.thumbnail_count, Some(123));
        assert_eq!(info.tile_width, Some(10));
    }

    #[test]
    fn keeps_only_video_libraries_and_collections() {
        let library = |collection_type: Option<&str>| BaseItemDto {
            collection_type: collection_type.map(str::to_string),
            ..BaseItemDto::default()
        };

        for kept in [
            None,
            Some("movies"),
            Some("tvshows"),
            Some("homevideos"),
            Some("musicvideos"),
            Some("trailers"),
            Some("boxsets"),
            Some("collections"),
            Some("folders"),
            Some("Movies"),
        ] {
            assert!(library(kept).is_video_library(), "kept {kept:?}");
        }

        for removed in [
            Some("music"),
            Some("books"),
            Some("photos"),
            Some("playlists"),
            Some("livetv"),
            Some("games"),
        ] {
            assert!(!library(removed).is_video_library(), "removed {removed:?}");
        }
    }
}
