use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct AuthenticationUser {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name", default)]
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AuthenticationResult {
    #[serde(rename = "AccessToken")]
    pub access_token: String,
    #[serde(rename = "User")]
    pub user: AuthenticationUser,
    #[serde(rename = "ServerId", default)]
    pub server_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PublicServerInfo {
    #[serde(rename(deserialize = "Id", serialize = "id"), default)]
    pub id: String,
    #[serde(rename(deserialize = "ServerName", serialize = "server_name"), default)]
    pub server_name: String,
    #[serde(rename(deserialize = "Version", serialize = "version"), default)]
    pub version: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ItemsEnvelope {
    #[serde(rename = "Items", default)]
    pub items: Vec<JellyfinItem>,
    #[serde(rename = "TotalRecordCount", default)]
    pub total_record_count: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RecommendationGroup {
    #[serde(rename = "Items", default)]
    pub items: Vec<JellyfinItem>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct LibraryView {
    #[serde(rename(deserialize = "Id", serialize = "id"))]
    pub id: String,
    #[serde(rename(deserialize = "Name", serialize = "name"), default)]
    pub name: String,
    #[serde(rename(deserialize = "CollectionType", serialize = "collection_type"))]
    pub collection_type: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ViewsEnvelope {
    #[serde(rename = "Items", default)]
    pub items: Vec<LibraryView>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct JellyfinItem {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "Type", default)]
    pub item_type: String,
    #[serde(rename = "Overview")]
    pub overview: Option<String>,
    #[serde(rename = "ProductionYear")]
    pub year: Option<i32>,
    #[serde(rename = "PremiereDate")]
    pub premiered: Option<String>,
    #[serde(rename = "DateCreated")]
    pub date_created: Option<String>,
    #[serde(rename = "RunTimeTicks")]
    pub runtime_ticks: Option<i64>,
    #[serde(rename = "OfficialRating")]
    pub mpaa: Option<String>,
    #[serde(rename = "CommunityRating")]
    pub community_rating: Option<f64>,
    #[serde(rename = "Genres")]
    pub genres: Option<Vec<String>>,
    #[serde(rename = "Studios")]
    pub studios: Option<Vec<Named>>,
    #[serde(rename = "People")]
    pub people: Option<Vec<Person>>,
    #[serde(rename = "UserData")]
    pub user_data: Option<UserData>,
    #[serde(rename = "SeriesId")]
    pub series_id: Option<String>,
    #[serde(rename = "SeriesName")]
    pub series_name: Option<String>,
    #[serde(rename = "ParentId")]
    pub parent_id: Option<String>,
    #[serde(rename = "SeasonId")]
    pub season_id: Option<String>,
    #[serde(rename = "ParentIndexNumber")]
    pub parent_index: Option<i32>,
    #[serde(rename = "IndexNumber")]
    pub index_number: Option<i32>,
    #[serde(rename = "ProviderIds")]
    pub provider_ids: Option<serde_json::Value>,
    #[serde(rename = "MediaSources")]
    pub media_sources: Option<Vec<MediaSource>>,
    /// Set on library lists. Alternate copies are not separate items.
    #[serde(default, rename = "MediaSourceCount")]
    pub media_source_count: Option<i32>,
    #[serde(rename = "MediaStreams")]
    pub media_streams: Option<Vec<MediaStream>>,
    /// Primary version id when this item is an alternate (Merge Versions).
    #[serde(rename = "PrimaryVersionId")]
    pub primary_version_id: Option<String>,
    #[serde(default, rename = "Taglines")]
    pub taglines: Option<Vec<String>>,
    #[serde(default, rename = "OriginalTitle")]
    pub original_title: Option<String>,
    #[serde(default, rename = "Tags")]
    pub tags: Option<Vec<String>>,
    #[serde(default, rename = "ProductionLocations")]
    pub production_locations: Option<Vec<String>>,
    #[serde(default, rename = "RemoteTrailers")]
    pub remote_trailers: Option<Vec<RemoteTrailer>>,
    #[serde(default, rename = "SortName")]
    pub sort_name: Option<String>,
    #[serde(default, rename = "Status")]
    pub status: Option<String>,
    #[serde(default, rename = "ImageTags")]
    pub image_tags: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, rename = "BackdropImageTags")]
    pub backdrop_image_tags: Option<Vec<String>>,
    #[serde(default, rename = "VoteCount")]
    pub vote_count: Option<i32>,
    #[serde(default, rename = "SeriesPrimaryImageTag")]
    pub series_primary_image_tag: Option<String>,
    #[serde(default, rename = "ParentBackdropItemId")]
    pub parent_backdrop_item_id: Option<String>,
    #[serde(default, rename = "ParentBackdropImageTags")]
    pub parent_backdrop_image_tags: Option<Vec<String>>,
    #[serde(default, rename = "ParentPrimaryImageItemId")]
    pub parent_primary_image_item_id: Option<String>,
    #[serde(default, rename = "ParentPrimaryImageTag")]
    pub parent_primary_image_tag: Option<String>,
    #[serde(default, rename = "ParentThumbItemId")]
    pub parent_thumb_item_id: Option<String>,
    #[serde(default, rename = "ParentThumbImageTag")]
    pub parent_thumb_image_tag: Option<String>,
    #[serde(default, rename = "ParentLogoItemId")]
    pub parent_logo_item_id: Option<String>,
    #[serde(default, rename = "ParentLogoImageTag")]
    pub parent_logo_image_tag: Option<String>,
}

impl JellyfinItem {
    /// First non-empty Jellyfin tagline. The API field is `Taglines`, a list.
    pub fn tagline(&self) -> String {
        self.taglines
            .as_ref()
            .and_then(|lines| {
                lines
                    .iter()
                    .map(|s| s.trim())
                    .find(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default()
    }

    pub fn display_original_title(&self) -> String {
        self.original_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.name.as_str())
            .to_string()
    }
}

/// `tt` plus digits. A leading `TT` is lowercased. Non-numeric values are lowercased and kept.
pub fn normalize_imdb_id(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("tt").unwrap_or(lower.as_str());
    if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
        format!("tt{rest}")
    } else {
        lower
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RemoteTrailer {
    #[serde(rename = "Url")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Named {
    #[serde(rename = "Name")]
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Person {
    #[serde(rename = "Id")]
    pub id: Option<String>,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Role")]
    pub role: Option<String>,
    #[serde(rename = "Type")]
    pub person_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UserData {
    #[serde(rename = "PlayCount")]
    pub play_count: Option<i32>,
    #[serde(rename = "Played", default)]
    pub played: bool,
    #[serde(rename = "PlaybackPositionTicks")]
    pub position_ticks: Option<i64>,
    #[serde(rename = "LastPlayedDate")]
    pub last_played: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MediaSource {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(default, rename = "Name")]
    pub name: Option<String>,
    #[serde(rename = "Path")]
    pub path: Option<String>,
    #[serde(rename = "Container")]
    pub container: Option<String>,
    #[serde(rename = "Size")]
    pub size: Option<i64>,
    #[serde(rename = "Bitrate")]
    pub bitrate: Option<i64>,
    #[serde(rename = "SupportsDirectPlay", default)]
    pub supports_direct_play: bool,
    #[serde(rename = "SupportsDirectStream", default)]
    pub supports_direct_stream: bool,
    #[serde(rename = "DirectStreamUrl")]
    pub direct_stream_url: Option<String>,
    #[serde(rename = "TranscodingUrl")]
    pub transcoding_url: Option<String>,
    #[serde(rename = "MediaStreams")]
    pub media_streams: Option<Vec<MediaStream>>,
    #[serde(default, rename = "DefaultAudioStreamIndex")]
    pub default_audio_stream_index: Option<i32>,
    #[serde(default, rename = "DefaultSubtitleStreamIndex")]
    pub default_subtitle_stream_index: Option<i32>,
}

/// Width-aware bucket. Cropped 3840x1600 stays 2160; cropped 1920x800 stays 1080.
/// Zero size is unknown (0), not SD.
pub fn resolution_tier(width: i32, height: i32) -> i32 {
    if width <= 0 && height <= 0 {
        return 0;
    }
    if width >= 3000 || height >= 2000 {
        2160
    } else if width >= 2400 || height >= 1400 {
        1440
    } else if width >= 1800 || height >= 1000 {
        1080
    } else if width >= 1200 || height >= 700 {
        720
    } else {
        480
    }
}

impl MediaSource {
    pub fn video_stream(&self) -> Option<&MediaStream> {
        self.media_streams.as_ref().and_then(|streams| {
            streams
                .iter()
                .filter(|s| s.stream_type == "Video")
                .max_by_key(|s| {
                    resolution_tier(s.width.unwrap_or(0), s.height.unwrap_or(0))
                })
        })
    }

    pub fn resolution_tier(&self) -> i32 {
        self.video_stream()
            .map(|s| resolution_tier(s.width.unwrap_or(0), s.height.unwrap_or(0)))
            .unwrap_or(0)
    }

    /// `dolbyvision`, `hdr10`, `hlg`, or empty.
    pub fn hdr_label(&self) -> String {
        self.video_stream()
            .map(|s| s.hdr_type())
            .unwrap_or_default()
    }

    /// Direct play first, then resolution tier, then bitrate. Matches automatic playback choice.
    pub fn playback_rank(&self) -> (i64, i32, i64) {
        let direct = if self.supports_direct_play || self.supports_direct_stream {
            1
        } else {
            0
        };
        (direct, self.resolution_tier(), self.bitrate.unwrap_or(0))
    }

    pub fn is_playable(&self) -> bool {
        self.supports_direct_play
            || self.supports_direct_stream
            || self
                .transcoding_url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
    }

    pub fn normalized_video_codec(&self) -> String {
        self.media_streams
            .as_ref()
            .and_then(|streams| streams.iter().find(|s| s.stream_type == "Video"))
            .map(|s| s.normalized_video_codec())
            .unwrap_or_default()
    }

    pub fn version_label(&self) -> String {
        let res = match self.resolution_tier() {
            2160 => "2160p",
            1440 => "1440p",
            1080 => "1080p",
            720 => "720p",
            480 => "SD",
            _ => "",
        };
        let codec = self.normalized_video_codec();
        let raw = self
            .name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| {
                self.path.as_deref().and_then(|p| {
                    let file = p.rsplit(['/', '\\']).next().unwrap_or(p);
                    file.strip_suffix(".mkv")
                        .or_else(|| file.strip_suffix(".mp4"))
                        .or(Some(file))
                })
            })
            .unwrap_or("");

        let cleaned = clean_version_name(raw);
        if cleaned.is_empty() {
            let mut parts = Vec::new();
            if !res.is_empty() {
                parts.push(res);
            }
            if !codec.is_empty() {
                parts.push(codec.as_str());
            }
            if parts.is_empty() {
                self.id.chars().take(8).collect()
            } else {
                parts.join(" ")
            }
        } else {
            let upper = cleaned.to_uppercase();
            let has_res = upper.contains("2160")
                || upper.contains("1440")
                || upper.contains("1080")
                || upper.contains("720")
                || upper.contains("4K")
                || upper.contains("UHD")
                || upper.contains("FHD")
                || upper.contains("HD");
            if has_res || res.is_empty() {
                cleaned
            } else {
                format!("{res} {cleaned}")
            }
        }
    }
}

pub fn clean_version_name(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(idx) = s.rfind("]-") {
        // Sonarr puts the version tag in the last [ ... ] before -{Group}.
        if let Some(open) = s[..idx].rfind('[') {
            s = &s[open + 1..idx];
        } else {
            s = &s[..idx];
        }
    }
    s.trim_matches(|c: char| c == '[' || c == ']' || c == '-' || c == ' ' || c == '.')
        .to_string()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MediaStream {
    #[serde(rename = "Type")]
    pub stream_type: String,
    #[serde(rename = "Index", default)]
    pub index: i32,
    #[serde(rename = "Language")]
    pub language: Option<String>,
    #[serde(rename = "Codec")]
    pub codec: Option<String>,
    #[serde(rename = "IsExternal", default)]
    pub is_external: bool,
    #[serde(rename = "IsTextSubtitleStream", default)]
    pub is_text_subtitle: bool,
    #[serde(rename = "SupportsExternalStream", default)]
    pub supports_external_stream: bool,
    #[serde(rename = "DeliveryUrl")]
    pub delivery_url: Option<String>,
    #[serde(rename = "IsDefault", default)]
    pub is_default: bool,
    #[serde(rename = "IsForced", default)]
    pub is_forced: bool,
    #[serde(rename = "Width")]
    pub width: Option<i32>,
    #[serde(rename = "Height")]
    pub height: Option<i32>,
    #[serde(rename = "Channels")]
    pub channels: Option<i32>,
    #[serde(rename = "AspectRatio")]
    pub aspect_ratio: Option<String>,
    #[serde(rename = "Profile")]
    pub profile: Option<String>,
    #[serde(rename = "VideoRangeType")]
    pub video_range_type: Option<String>,
    #[serde(rename = "DvProfile")]
    pub dv_profile: Option<serde_json::Value>,
}

impl MediaStream {
    pub fn normalized_video_codec(&self) -> String {
        let codec = self.codec.as_deref().unwrap_or("").to_ascii_lowercase();
        let profile = self.profile.as_deref().unwrap_or("").to_ascii_lowercase();
        if codec.contains("msmpeg4") {
            "divx".to_string()
        } else if codec.contains("mpeg4") && (profile.contains("simple") || profile.is_empty()) {
            "xvid".to_string()
        } else {
            codec
        }
    }

    pub fn normalized_audio_codec(&self) -> String {
        let codec = self.codec.as_deref().unwrap_or("").to_ascii_lowercase();
        let profile = self.profile.as_deref().unwrap_or("").to_ascii_lowercase();
        if profile.contains("dts-hd ma") {
            "dtshd_ma".to_string()
        } else if profile.contains("dts-hd hra") {
            "dtshd_hra".to_string()
        } else if profile.contains("dts:x") {
            "dts_x".to_string()
        } else {
            codec
        }
    }

    pub fn parsed_aspect_ratio(&self) -> f64 {
        if let Some((w, h)) = self.aspect_ratio.as_deref().and_then(|s| s.split_once(':'))
            && let (Ok(wf), Ok(hf)) = (w.trim().parse::<f64>(), h.trim().parse::<f64>())
            && hf > 0.0
        {
            return (wf / hf * 1000.0).round() / 1000.0;
        }
        if let (Some(w), Some(h)) = (self.width, self.height)
            && h > 0
        {
            return ((w as f64) / (h as f64) * 1000.0).round() / 1000.0;
        }
        1.778
    }

    pub fn hdr_type(&self) -> String {
        let has_dv_profile = match self.dv_profile.as_ref() {
            Some(serde_json::Value::Number(n)) => n.as_i64().is_some_and(|v| v > 0),
            Some(serde_json::Value::String(s)) => {
                let trimmed = s.trim();
                !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("0")
                    && !trimmed.eq_ignore_ascii_case("none")
                    && trimmed.parse::<i64>().map_or(true, |v| v > 0)
            }
            _ => false,
        };
        if has_dv_profile {
            return "dolbyvision".to_string();
        }
        if let Some(ref vrt) = self.video_range_type {
            let u = vrt.to_ascii_uppercase();
            if u.contains("DOVI") {
                return "dolbyvision".to_string();
            }
            if u.contains("HDR10PLUS") || u.contains("HDR10+") {
                return "hdr10plus".to_string();
            }
            if u.contains("HDR10") {
                return "hdr10".to_string();
            }
            if u.contains("HLG") {
                return "hlg".to_string();
            }
        }
        if let Some(p) = self.profile.as_deref()
            && p.to_ascii_lowercase().contains("dolby vision")
        {
            return "dolbyvision".to_string();
        }
        String::new()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlaybackInfoResponse {
    #[serde(rename = "MediaSources", default)]
    pub media_sources: Vec<MediaSource>,
    #[serde(rename = "PlaySessionId")]
    pub play_session_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct KodiSyncQueueUserData {
    #[serde(rename = "ItemId")]
    pub item_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct KodiSyncQueueResponse {
    #[serde(rename = "Items", default)]
    pub items: Vec<KodiSyncQueueItem>,
    #[serde(rename = "ItemsAdded", default)]
    pub items_added: Vec<String>,
    #[serde(rename = "ItemsRemoved", default)]
    pub items_removed: Vec<String>,
    #[serde(rename = "ItemsUpdated", default)]
    pub items_updated: Vec<String>,
    #[serde(rename = "UserDataChanged", default)]
    pub user_data_changed: Vec<KodiSyncQueueUserData>,
}

impl KodiSyncQueueResponse {
    /// Normalize both legacy `Items` arrays and Jellyfin's `KodiSyncQueue` response
    /// (`ItemsAdded`, `ItemsUpdated`, `UserDataChanged`, `ItemsRemoved`) into a deduplicated list.
    /// When an ID appears in both an upsert and `ItemsRemoved`, keep the upsert so
    /// `apply_kodisync` reconciles against the server's live state (`get_item` -> 200 updates, 404 deletes).
    pub fn into_items(self) -> Vec<KodiSyncQueueItem> {
        let mut out = self.items;
        let mut seen_upserts: std::collections::HashSet<String> = out
            .iter()
            .filter(|i| i.change_type.as_deref() != Some("Removed"))
            .filter_map(|i| i.item_id.clone())
            .collect();
        let mut seen_removed: std::collections::HashSet<String> = out
            .iter()
            .filter(|i| i.change_type.as_deref() == Some("Removed"))
            .filter_map(|i| i.item_id.clone())
            .collect();

        let mut push_upsert = |id: String, kind: &'static str| {
            if !id.is_empty() && seen_upserts.insert(id.clone()) {
                out.push(KodiSyncQueueItem {
                    item_id: Some(id),
                    item_type: None,
                    change_type: Some(kind.into()),
                });
            }
        };

        for id in self.items_added {
            push_upsert(id, "Added");
        }
        for id in self.items_updated {
            push_upsert(id, "Updated");
        }
        for ud in self.user_data_changed {
            if let Some(id) = ud.item_id {
                push_upsert(id, "UserDataChanged");
            }
        }
        for id in self.items_removed {
            if !id.is_empty() && !seen_upserts.contains(&id) && seen_removed.insert(id.clone()) {
                out.push(KodiSyncQueueItem {
                    item_id: Some(id),
                    item_type: None,
                    change_type: Some("Removed".into()),
                });
            }
        }
        out
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct KodiSyncQueueItem {
    #[serde(rename = "ItemId")]
    pub item_id: Option<String>,
    #[serde(rename = "ItemType")]
    pub item_type: Option<String>,
    /// Added / Removed / Updated depending on plugin version.
    #[serde(rename = "Type")]
    pub change_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hdr_type_ignores_zero_and_null_dv_profile() {
        for dv in [Some(json!(0)), Some(json!("0")), Some(json!(null))] {
            let stream = MediaStream {
                video_range_type: Some("SDR".into()),
                dv_profile: dv,
                ..Default::default()
            };
            assert_eq!(stream.hdr_type(), "");
        }
        let none_str = MediaStream {
            video_range_type: Some("SDR".into()),
            dv_profile: Some(json!("none")),
            ..Default::default()
        };
        assert_eq!(none_str.hdr_type(), "");
    }

    #[test]
    fn media_source_deserializes_default_track_indices() {
        let source: MediaSource = serde_json::from_value(json!({
            "Id": "src",
            "DefaultAudioStreamIndex": 1,
            "DefaultSubtitleStreamIndex": -1
        }))
        .unwrap();
        assert_eq!(source.default_audio_stream_index, Some(1));
        assert_eq!(source.default_subtitle_stream_index, Some(-1));
    }

    #[test]
    fn hdr_type_distinguishes_hdr10plus() {
        let hdr10_plus_word = MediaStream {
            video_range_type: Some("HDR10Plus".into()),
            ..Default::default()
        };
        assert_eq!(hdr10_plus_word.hdr_type(), "hdr10plus");

        let hdr10_plus_sym = MediaStream {
            video_range_type: Some("HDR10+".into()),
            ..Default::default()
        };
        assert_eq!(hdr10_plus_sym.hdr_type(), "hdr10plus");

        let hdr10 = MediaStream {
            video_range_type: Some("HDR10".into()),
            ..Default::default()
        };
        assert_eq!(hdr10.hdr_type(), "hdr10");

        let dv = MediaStream {
            dv_profile: Some(json!(7)),
            ..Default::default()
        };
        assert_eq!(dv.hdr_type(), "dolbyvision");
    }
}

