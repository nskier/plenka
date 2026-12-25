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

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BaseItemDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_title: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_name: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overview: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Box<[String]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub studios: Option<Box<[NameIdDto]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(rename = "Type", skip_serializing_if = "Option::is_none")]
    pub type_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub production_year: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub community_rating: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_rating: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premiere_date: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_last_saved: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_time_ticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_access: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_index_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_number_end: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_index_number_end: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_image_aspect_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_tags: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backdrop_image_tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_backdrop_image_tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_data: Option<UserDataDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_sources: Option<Vec<MediaSourceInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_streams: Option<Box<[MediaStream]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters: Option<Box<[ChapterInfo]>>,
    // Keeps the common None case on list items at 8 bytes instead of 48 bytes.
    #[allow(clippy::box_collection)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trickplay: Option<Box<HashMap<String, HashMap<String, TrickplayInfo>>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recursive_item_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_folder: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_trailers: Option<Box<[MediaUrl]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_backdrop_item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_logo_item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_logo_image_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thumb_item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thumb_image_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_primary_image_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_trailer_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub movie_count: Option<i64>,
    #[serde(skip)]
    pub(crate) trickplay_loaded: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct NameIdDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchHintResult {
    pub search_hints: Option<Vec<SearchHint>>,
    pub total_record_count: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchHint {
    pub item_id: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
    #[serde(rename = "Type")]
    pub type_field: Option<String>,
    pub production_year: Option<i64>,
    pub primary_image_tag: Option<String>,
    pub thumb_image_tag: Option<String>,
    pub backdrop_image_tag: Option<String>,
    pub backdrop_image_item_id: Option<String>,
    pub run_time_ticks: Option<i64>,
    pub series: Option<String>,
    pub series_id: Option<String>,
    pub season_id: Option<String>,
    pub index_number: Option<i64>,
    pub parent_index_number: Option<i64>,
    pub primary_image_aspect_ratio: Option<f64>,
}

impl SearchHint {
    pub fn into_base_item_dto(self) -> BaseItemDto {
        let mut tags = HashMap::new();
        if let Some(t) = self.primary_image_tag.filter(|t| !t.is_empty()) {
            tags.insert("Primary".to_string(), t);
        }
        if let Some(t) = self.thumb_image_tag.filter(|t| !t.is_empty()) {
            tags.insert("Thumb".to_string(), t);
        }
        BaseItemDto {
            id: self
                .item_id
                .filter(|s| !s.is_empty())
                .or_else(|| self.id.filter(|s| !s.is_empty())),
            name: self.name.filter(|s| !s.is_empty()),
            type_field: self.type_field,
            production_year: self.production_year,
            run_time_ticks: self.run_time_ticks,
            series_name: self.series.filter(|s| !s.is_empty()),
            series_id: self.series_id,
            season_id: self.season_id,
            index_number: self.index_number,
            parent_index_number: self.parent_index_number,
            primary_image_aspect_ratio: self.primary_image_aspect_ratio,
            image_tags: (!tags.is_empty()).then_some(tags),
            backdrop_image_tags: self
                .backdrop_image_tag
                .filter(|t| !t.is_empty())
                .map(|t| vec![t]),
            parent_backdrop_item_id: self.backdrop_image_item_id,
            ..Default::default()
        }
    }
}

impl BaseItemDto {
    pub fn content_eq(&self, other: &Self) -> bool {
        if self.etag != other.etag || self.date_last_saved != other.date_last_saved {
            return false;
        }
        match (serde_json::to_value(self), serde_json::to_value(other)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }

    /// Merge `incoming` onto `self` without discarding detail-only fields
    /// (streams, chapters, trickplay, overview) when `incoming` is a shallower
    /// summary DTO. Marks detail stale if `etag` or `date_last_saved` changed.
    pub fn merge_with_incoming(
        &self,
        incoming: &Self,
        incoming_is_detail: bool,
        existing_is_detail: bool,
    ) -> (Self, bool) {
        if incoming_is_detail {
            let mut merged = incoming.clone();
            merged.parent_id = merged.parent_id.or_else(|| self.parent_id.clone());
            merged.sort_name = merged.sort_name.or_else(|| self.sort_name.clone());
            merged.original_title = merged
                .original_title
                .or_else(|| self.original_title.clone());
            return (merged, true);
        }

        let metadata_changed =
            (incoming.etag.is_some() && self.etag.is_some() && incoming.etag != self.etag)
                || (incoming.date_last_saved.is_some()
                    && self.date_last_saved.is_some()
                    && incoming.date_last_saved != self.date_last_saved);

        let merged = match (serde_json::to_value(self), serde_json::to_value(incoming)) {
            (Ok(serde_json::Value::Object(mut base)), Ok(serde_json::Value::Object(delta))) => {
                for (k, v) in delta {
                    if !v.is_null() {
                        base.insert(k, v);
                    }
                }
                serde_json::from_value(serde_json::Value::Object(base))
                    .unwrap_or_else(|_| incoming.clone())
            }
            _ => incoming.clone(),
        };
        (merged, existing_is_detail && !metadata_changed)
    }
}

pub fn items_content_eq(left: &[BaseItemDto], right: &[BaseItemDto]) -> bool {
    left.len() == right.len() && left.iter().zip(right.iter()).all(|(a, b)| a.content_eq(b))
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

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserDataDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub played: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playback_position_ticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub played_percentage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unplayed_item_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_played_date: Option<String>,
}

/// Normalize a Jellyfin GUID/ID for comparison across REST (often dashless)
/// and WebSocket payloads (often hyphenated).
pub fn normalize_jellyfin_id(id: &str) -> String {
    id.chars()
        .filter(|&c| c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

pub fn jellyfin_ids_equal(a: &str, b: &str) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && a.bytes()
            .filter(|&c| c != b'-')
            .map(|c| c.to_ascii_lowercase())
            .eq(b
                .bytes()
                .filter(|&c| c != b'-')
                .map(|c| c.to_ascii_lowercase()))
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserDataChangeItem {
    #[serde(default)]
    pub item_id: String,
    #[serde(flatten)]
    pub user_data: UserDataDto,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryChangeDelta {
    pub item_ids: Vec<String>,
    pub folder_ids: Vec<String>,
    pub removed_ids: Vec<String>,
}

impl LibraryChangeDelta {
    pub fn is_empty(&self) -> bool {
        self.item_ids.is_empty() && self.folder_ids.is_empty() && self.removed_ids.is_empty()
    }

    pub fn touches_item(&self, item_id: &str) -> bool {
        self.item_ids
            .iter()
            .chain(self.removed_ids.iter())
            .any(|id| jellyfin_ids_equal(id, item_id))
    }

    pub fn touches_folder(&self, folder_id: &str) -> bool {
        self.folder_ids
            .iter()
            .any(|id| jellyfin_ids_equal(id, folder_id))
            || self.touches_item(folder_id)
    }

    pub fn merge(&mut self, other: Self) {
        extend_unique_ids(&mut self.item_ids, other.item_ids);
        extend_unique_ids(&mut self.folder_ids, other.folder_ids);
        extend_unique_ids(&mut self.removed_ids, other.removed_ids);
    }
}

fn extend_unique_ids(target: &mut Vec<String>, incoming: Vec<String>) {
    for id in incoming {
        if !id.is_empty() && !target.iter().any(|e| jellyfin_ids_equal(e, &id)) {
            target.push(id);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaSourceInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_time_ticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_direct_play: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_direct_stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_transcoding: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcoding_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_streams: Option<Vec<MediaStream>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_audio_stream_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_subtitle_stream_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_stream_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_type: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaStream {
    #[serde(rename = "Type", default)]
    pub stream_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_rate: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_external: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_forced: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_external_url: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChapterInfo {
    pub start_position_ticks: Option<i64>,
    pub name: Option<String>,
    pub image_tag: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TrickplayInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tile_width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tile_height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tile_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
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

    #[test]
    fn serializing_models_skips_none_fields_and_round_trips() {
        let item = BaseItemDto {
            id: Some("movie-1".into()),
            name: Some("Example".into()),
            type_field: Some("Movie".into()),
            user_data: Some(UserDataDto {
                played: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&item).unwrap();
        assert!(!json.contains("null"), "serialized JSON had nulls: {json}");
        let decoded: BaseItemDto = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.id.as_deref(), Some("movie-1"));
        assert_eq!(decoded.user_data.unwrap().played, Some(false));
    }
}
