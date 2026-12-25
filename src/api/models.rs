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
    pub access_token: Option<String>,
    pub server_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QuickConnectResult {
    #[serde(default)]
    pub authenticated: bool,
    pub secret: Option<String>,
    pub code: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueryResult<T> {
    pub items: Option<Vec<T>>,
    pub total_record_count: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserDto {
    pub name: Option<String>,
    pub id: Option<String>,
    pub server_id: Option<String>,
    pub has_password: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BaseItemDto {
    pub name: Option<String>,
    pub original_title: Option<String>,
    pub server_id: Option<String>,
    pub id: Option<String>,
    pub etag: Option<String>,
    pub overview: Option<String>,
    pub genres: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub studios: Option<Vec<NameIdDto>>,
    pub parent_id: Option<String>,
    #[serde(rename = "Type")]
    pub type_field: Option<String>,
    pub collection_type: Option<String>,
    pub production_year: Option<i64>,
    pub community_rating: Option<f64>,
    pub official_rating: Option<String>,
    pub premiere_date: Option<String>,
    pub date_last_saved: Option<String>,
    pub run_time_ticks: Option<i64>,
    pub play_access: Option<String>,
    pub series_name: Option<String>,
    pub season_name: Option<String>,
    pub parent_index_number: Option<i64>,
    pub index_number: Option<i64>,
    pub index_number_end: Option<i64>,
    pub parent_index_number_end: Option<i64>,
    pub container: Option<String>,
    pub height: Option<i64>,
    pub width: Option<i64>,
    pub primary_image_aspect_ratio: Option<f64>,
    pub path: Option<String>,
    pub image_tags: Option<HashMap<String, String>>,
    pub backdrop_image_tags: Option<Vec<String>>,
    pub parent_backdrop_image_tags: Option<Vec<String>>,
    pub user_data: Option<UserDataDto>,
    pub media_sources: Option<Vec<MediaSourceInfo>>,
    pub media_streams: Option<Vec<MediaStream>>,
    pub chapters: Option<Vec<ChapterInfo>>,
    pub trickplay: Option<HashMap<String, HashMap<String, TrickplayInfo>>>,
    pub child_count: Option<i64>,
    pub season_id: Option<String>,
    pub series_id: Option<String>,
    pub is_folder: Option<bool>,
    pub remote_trailers: Option<Vec<MediaUrl>>,
    pub parent_backdrop_item_id: Option<String>,
    pub parent_logo_item_id: Option<String>,
    pub parent_logo_image_tag: Option<String>,
    pub parent_thumb_item_id: Option<String>,
    pub parent_thumb_image_tag: Option<String>,
    pub series_primary_image_tag: Option<String>,
    pub local_trailer_count: Option<i64>,
    pub series_count: Option<i64>,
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
            .and_then(|tags| tags.get(kind))
            .filter(|tag| !tag.is_empty())
            .cloned()
    }

    pub fn backdrop_tag(&self) -> Option<String> {
        self.backdrop_image_tags
            .as_ref()
            .and_then(|tags| tags.iter().find(|tag| !tag.is_empty()).cloned())
            .or_else(|| self.image_tag("Backdrop"))
    }

    /// Resolve a verified backdrop `(item_id, tag)` without tagless `/Backdrop` requests.
    pub fn backdrop_source(&self) -> Option<(String, String)> {
        if let Some(tag) = self.backdrop_tag() {
            return self
                .id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| (id.to_string(), tag));
        }
        let parent_id = self
            .parent_backdrop_item_id
            .as_deref()
            .filter(|id| !id.is_empty())?;
        let tag = self
            .parent_backdrop_image_tags
            .as_ref()?
            .iter()
            .find(|tag| !tag.is_empty())?;
        Some((parent_id.to_string(), tag.clone()))
    }

    /// Resolve a verified Clear Logo `(item_id, tag)` without tagless `/Logo` requests.
    pub fn logo_source(&self) -> Option<(String, String)> {
        if let (Some(id), Some(tag)) = (
            self.id.as_deref().filter(|id| !id.is_empty()),
            self.image_tag("Logo"),
        ) {
            return Some((id.to_string(), tag));
        }
        let parent_id = self
            .parent_logo_item_id
            .as_deref()
            .filter(|id| !id.is_empty())?;
        let tag = self
            .parent_logo_image_tag
            .as_deref()
            .filter(|tag| !tag.is_empty())?;
        Some((parent_id.to_string(), tag.to_string()))
    }

    /// Only video libraries and collections belong in this video player.
    /// Music, books, photos, playlists, and other non-video views are
    /// excluded from the app and from sync.
    pub fn is_video_library(&self) -> bool {
        matches!(
            self.collection_type
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "" | "unknown"
                | "mixed"
                | "folders"
                | "movies"
                | "tvshows"
                | "homevideos"
                | "musicvideos"
                | "trailers"
                | "boxsets"
                | "collections"
        )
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
    pub playback_position_ticks: Option<i64>,
    pub play_count: Option<i64>,
    pub played_percentage: Option<f64>,
    pub unplayed_item_count: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaSourceInfo {
    pub id: Option<String>,
    pub name: Option<String>,
    pub path: Option<String>,
    pub protocol: Option<String>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub bitrate: Option<i64>,
    pub run_time_ticks: Option<i64>,
    pub supports_direct_play: Option<bool>,
    pub supports_direct_stream: Option<bool>,
    pub supports_transcoding: Option<bool>,
    pub transcoding_url: Option<String>,
    pub media_streams: Option<Vec<MediaStream>>,
    pub default_audio_stream_index: Option<i64>,
    pub default_subtitle_stream_index: Option<i64>,
    pub live_stream_id: Option<String>,
    pub video_type: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaStream {
    #[serde(rename = "Type", default)]
    pub stream_type: String,
    pub index: Option<i64>,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<i64>,
    pub bit_rate: Option<i64>,
    pub is_default: Option<bool>,
    pub is_external: Option<bool>,
    pub is_forced: Option<bool>,
    pub is_external_url: Option<bool>,
    pub delivery_method: Option<String>,
    pub delivery_url: Option<String>,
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
    pub start_position_ticks: Option<i64>,
    pub name: Option<String>,
    pub image_tag: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TrickplayInfo {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub interval: Option<i64>,
    pub tile_width: Option<i64>,
    pub tile_height: Option<i64>,
    pub tile_count: Option<i64>,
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
    pub play_session_id: Option<String>,
    pub user_data: Option<UserDataDto>,
    pub item_id: Option<String>,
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
    fn parses_artwork_tags_and_requires_verified_backdrop_and_logo_tags() {
        let ep: BaseItemDto = serde_json::from_value(serde_json::json!({
            "Id": "ep-1",
            "Type": "Episode",
            "SeriesId": "series-1",
            "ParentThumbItemId": "series-1",
            "ParentThumbImageTag": "thumb-tag-1",
            "SeriesPrimaryImageTag": "series-primary-1",
            "ParentBackdropItemId": "series-1",
            "ParentLogoItemId": "series-1",
            "ImageTags": { "Primary": "ep-primary-1", "Thumb": "" }
        }))
        .unwrap();

        assert_eq!(ep.parent_thumb_item_id.as_deref(), Some("series-1"));
        assert_eq!(ep.parent_thumb_image_tag.as_deref(), Some("thumb-tag-1"));
        assert_eq!(
            ep.series_primary_image_tag.as_deref(),
            Some("series-primary-1")
        );
        assert_eq!(ep.image_tag("Primary").as_deref(), Some("ep-primary-1"));
        assert_eq!(ep.image_tag("Thumb"), None);
        assert_eq!(ep.backdrop_source(), None);
        assert_eq!(ep.logo_source(), None);

        let mut tagged = ep;
        tagged.parent_backdrop_image_tags = Some(vec!["bd-1".into()]);
        tagged.parent_logo_image_tag = Some("logo-1".into());
        assert_eq!(
            tagged.backdrop_source(),
            Some(("series-1".into(), "bd-1".into()))
        );
        assert_eq!(
            tagged.logo_source(),
            Some(("series-1".into(), "logo-1".into()))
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
    fn defaults_missing_quick_connect_authenticated_and_stream_type() {
        let qc: QuickConnectResult = serde_json::from_value(serde_json::json!({
            "Secret": "sec",
            "Code": "123456"
        }))
        .unwrap();
        assert!(!qc.authenticated);
        assert_eq!(qc.secret.as_deref(), Some("sec"));

        let stream: MediaStream = serde_json::from_value(serde_json::json!({
            "Index": 2,
            "Codec": "aac"
        }))
        .unwrap();
        assert_eq!(stream.stream_type, "");
        assert_eq!(stream.index, Some(2));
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
