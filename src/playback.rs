use crate::error::{JellyError, Result};
use crate::jellyfin::types::{JellyfinItem, MediaSource, MediaStream};
use crate::jellyfin::JellyfinClient;
use crate::widgets::{KodiAudioStream, KodiVideoStream};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KodiSubtitleStream {
    pub language: String,
    pub is_default: bool,
    pub is_forced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleTrackInfo {
    pub url: String,
    pub language: String,
    pub codec: String,
    pub is_default: bool,
    pub is_forced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackStreams {
    pub video: Vec<KodiVideoStream>,
    pub audio: Vec<KodiAudioStream>,
    pub subtitle: Vec<KodiSubtitleStream>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceOption {
    pub id: String,
    pub name: String,
    pub stream_url: String,
    pub subtitles: Vec<SubtitleTrackInfo>,
    pub streams: PlaybackStreams,
    pub tier: i32,
    pub hdr: String,
    #[serde(default)]
    pub play_method: String,
}

#[derive(Debug, Serialize)]
pub struct PlayResolve {
    pub stream_url: String,
    pub subtitles: Vec<SubtitleTrackInfo>,
    pub account_key: String,
    pub item_id: String,
    pub media_source_id: String,
    pub play_session_id: String,
    pub play_method: String,
    pub resume_pos_secs: i64,
    pub duration_secs: i64,
    pub title: String,
    pub year: i32,
    pub plot: String,
    pub media_type: String,
    pub streams: PlaybackStreams,
    pub intro_start_secs: i64,
    pub intro_end_secs: i64,
    pub series_id: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub series_name: String,
    pub premiered: String,
    pub rating: f64,
    pub votes: i32,
    pub play_count: i32,
    pub unique_ids: std::collections::HashMap<String, String>,
    pub show_poster: String,
    pub show_fanart: String,
    pub show_landscape: String,
    pub show_clearart: String,
    pub show_clearlogo: String,
    pub thumb: String,
    pub next_episode: Option<NextEpisode>,
    pub available_sources: Vec<SourceOption>,
}

#[derive(Debug, Serialize)]
pub struct NextEpisode {
    pub id: String,
    pub title: String,
    pub plot: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub series_name: String,
    pub premiered: String,
    pub rating: f64,
    pub play_count: i32,
    pub runtime: i64,
    pub show_poster: String,
    pub show_fanart: String,
    pub show_landscape: String,
    pub show_clearart: String,
    pub show_clearlogo: String,
    pub thumb: String,
}

const PLAYBACK_OPTIONAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(24);
const PLAYBACK_HINT_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

pub async fn resolve_play(
    client: &JellyfinClient,
    state: Option<&std::sync::Arc<crate::state::AppState>>,
    item_id: &str,
    source_id: Option<&str>,
) -> Result<PlayResolve> {
    let started = std::time::Instant::now();
    let metadata_budget =
        optional_episode_budget(started.elapsed(), PLAYBACK_OPTIONAL_BUDGET, PLAYBACK_OPTIONAL_BUDGET);
    let cw_resume_pos = match state {
        Some(s) => s.get_cw_resume_pos(item_id).await,
        None => None,
    };
    let item_fut = bounded_optional(metadata_budget, client.get_item_once(item_id));
    tokio::pin!(item_fut);
    // Give the item metadata a brief head start so PlaybackInfo can carry start
    // ticks and matching-source track indices without delaying playback when
    // the metadata endpoint is slow.
    let (item_hint, item_resolved) = match tokio::time::timeout(
        PLAYBACK_HINT_WAIT,
        &mut item_fut,
    )
    .await
    {
        Ok(item) => (item, true),
        Err(_) => (None, false),
    };
    let item_start_ticks = item_hint
        .as_ref()
        .and_then(|i| i.user_data.as_ref())
        .and_then(|u| u.position_ticks);
    let early_start_ticks = cw_resume_pos
        .map(|s| s.saturating_mul(10_000_000))
        .or(item_start_ticks);
    let (audio_index, subtitle_index) = item_hint
        .as_ref()
        .map(|item| source_track_indices(item, source_id))
        .unwrap_or((None, None));
    let remaining_budget = optional_episode_budget(
        started.elapsed(),
        PLAYBACK_OPTIONAL_BUDGET,
        PLAYBACK_OPTIONAL_BUDGET,
    );
    let (info_res, item, intro_lookup) = match item_hint {
        Some(item) => {
            let (info, intro) = tokio::join!(
                client.playback_info(
                    item_id,
                    source_id,
                    early_start_ticks,
                    audio_index,
                    subtitle_index,
                ),
                bounded_optional(remaining_budget, client.media_intro(item_id)),
            );
            (info, Some(item), intro)
        }
        None if item_resolved => {
            let (info, intro) = tokio::join!(
                client.playback_info(item_id, source_id, early_start_ticks, None, None),
                bounded_optional(remaining_budget, client.media_intro(item_id)),
            );
            (info, None, intro)
        }
        None => {
            let (info, intro, item) = tokio::join!(
                client.playback_info(item_id, source_id, early_start_ticks, None, None),
                bounded_optional(remaining_budget, client.media_intro(item_id)),
                &mut item_fut,
            );
            (info, item, intro)
        }
    };

    let info = info_res?;
    let (intro_start_secs, intro_end_secs) = intro_lookup.unwrap_or((0, 0));

    let play_session_id = info
        .play_session_id
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("local-{}", uuid::Uuid::new_v4().simple()));

    let source = pick_source(&info.media_sources, source_id)
        .ok_or_else(|| JellyError::Api("PlaybackInfo returned no MediaSources".into()))?;

    let (stream_url, play_method) = stream_url_for(client, item_id, source)?;
    let subtitles = external_subs(client, item_id, source);
    let streams = extract_playback_streams(source.media_streams.as_deref().unwrap_or(&[]));

    let duration_secs = item
        .as_ref()
        .and_then(|i| i.runtime_ticks)
        .unwrap_or(0)
        / 10_000_000;

    let resume_pos_secs = final_resume_pos_secs(state, item_id, item.as_ref()).await;

    let title = item.as_ref().map(|i| i.name.clone()).unwrap_or_default();
    let plot = item
        .as_ref()
        .and_then(|i| i.overview.clone())
        .unwrap_or_default();
    let year = item.as_ref().and_then(|i| i.year).unwrap_or(0);
    let media_type = item
        .as_ref()
        .map(|i| i.item_type.to_ascii_lowercase())
        .unwrap_or_else(|| "video".into());
    let series_id = item
        .as_ref()
        .and_then(|i| i.series_id.clone())
        .unwrap_or_default();
    let is_episode = item.as_ref().is_some_and(|i| i.item_type.eq_ignore_ascii_case("episode"));
    let alternate_ids = crate::jellyfin::sibling_version_ids(
        item_id,
        item.as_ref(),
        &info.media_sources,
    );
    let (series_item, next_item) = if is_episode && !series_id.is_empty() {
        let budget = optional_episode_budget(
            started.elapsed(),
            PLAYBACK_OPTIONAL_BUDGET,
            std::time::Duration::from_secs(5),
        );
        resolve_optional_episode_context(
            budget,
            client.get_item(&series_id),
            client.adjacent_next_with_alternates(&series_id, item_id, &alternate_ids),
        )
        .await
    } else {
        (None, None)
    };

    let mut available_sources: Vec<SourceOption> = info
        .media_sources
        .iter()
        .filter_map(|s| {
            let (url, method) = stream_url_for(client, item_id, s).ok()?;
            let subs = external_subs(client, item_id, s);
            let strms = extract_playback_streams(s.media_streams.as_deref().unwrap_or(&[]));
            let name = s.version_label();
            Some(SourceOption {
                id: s.id.clone(),
                name,
                stream_url: url,
                subtitles: subs,
                streams: strms,
                tier: s.resolution_tier(),
                hdr: s.hdr_label(),
                play_method: method,
            })
        })
        .collect();

    if let Some(s) = state
        && !play_session_id.is_empty()
        && available_sources.iter().any(|opt| opt.play_method == "Transcode")
    {
        s.record_transcode_session(&play_session_id);
    }

    available_sources.sort_by_key(|s| {
        let rank = info
            .media_sources
            .iter()
            .find(|m| m.id == s.id)
            .map(|m| m.playback_rank())
            .unwrap_or((0, 0, 0));
        std::cmp::Reverse(rank)
    });

    Ok(PlayResolve {
        stream_url,
        subtitles,
        account_key: client.account_key(),
        item_id: item_id.to_string(),
        media_source_id: source.id.clone(),
        play_session_id,
        play_method,
        resume_pos_secs,
        duration_secs,
        title,
        year,
        plot,
        media_type,
        streams,
        intro_start_secs,
        intro_end_secs,
        series_id: series_id.clone(),
        season: item.as_ref().and_then(|i| i.parent_index),
        episode: item.as_ref().and_then(|i| i.index_number),
        series_name: item
            .as_ref()
            .and_then(|i| i.series_name.clone())
            .unwrap_or_default(),
        premiered: item
            .as_ref()
            .and_then(|i| i.premiered.clone())
            .map(|d| d.chars().take(10).collect())
            .unwrap_or_default(),
        rating: item.as_ref().and_then(|i| i.community_rating).unwrap_or(0.0),
        votes: item.as_ref().and_then(|i| i.vote_count).unwrap_or(0),
        play_count: item
            .as_ref()
            .and_then(|i| i.user_data.as_ref())
            .and_then(|u| u.play_count)
            .unwrap_or(0),
        unique_ids: merged_provider_ids(item.as_ref(), series_item.as_ref(), is_episode),
        show_poster: art_if(client, &series_id, series_item.as_ref(), "Primary", "Primary", 600),
        show_fanart: art_if(client, &series_id, series_item.as_ref(), "Backdrop", "Backdrop", 1280),
        show_landscape: art_if(client, &series_id, series_item.as_ref(), "Thumb", "Thumb", 800),
        show_clearart: art_if(client, &series_id, series_item.as_ref(), "Art", "Art", 800),
        show_clearlogo: art_if(client, &series_id, series_item.as_ref(), "Logo", "Logo", 800),
        thumb: art_if(client, item_id, item.as_ref(), "Primary", "Primary", 640),
        next_episode: next_item.as_ref().map(|n| next_episode_info(client, n, series_item.as_ref())),
        available_sources,
    })
}

async fn final_resume_pos_secs(
    state: Option<&std::sync::Arc<crate::state::AppState>>,
    item_id: &str,
    item: Option<&JellyfinItem>,
) -> i64 {
    let item_pos_secs = item
        .and_then(|i| i.user_data.as_ref())
        .and_then(|u| u.position_ticks)
        .unwrap_or(0)
        / 10_000_000;
    match state {
        Some(s) => s.get_cw_resume_pos(item_id).await.unwrap_or(item_pos_secs),
        None => item_pos_secs,
    }
}

fn default_audio_stream_index(streams: &[MediaStream]) -> Option<i32> {
    streams
        .iter()
        .filter(|s| s.stream_type == "Audio")
        .find(|s| s.is_default)
        .or_else(|| streams.iter().find(|s| s.stream_type == "Audio"))
        .map(|s| s.index)
}

fn default_subtitle_stream_index(streams: &[MediaStream]) -> Option<i32> {
    streams
        .iter()
        .find(|s| s.stream_type == "Subtitle" && s.is_default)
        .map(|s| s.index)
}

fn source_track_indices(
    item: &JellyfinItem,
    source_id: Option<&str>,
) -> (Option<i32>, Option<i32>) {
    let Some(source_id) = source_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let Some(source) = item.media_sources.as_ref().and_then(|sources| {
        sources
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(source_id))
    }) else {
        return (None, None);
    };
    let streams = source.media_streams.as_deref().unwrap_or(&[]);
    (
        source
            .default_audio_stream_index
            .or_else(|| default_audio_stream_index(streams)),
        source
            .default_subtitle_stream_index
            .or_else(|| default_subtitle_stream_index(streams)),
    )
}

fn optional_episode_budget(
    elapsed: std::time::Duration,
    caller_budget: std::time::Duration,
    per_step_cap: std::time::Duration,
) -> std::time::Duration {
    caller_budget.saturating_sub(elapsed).min(per_step_cap)
}

async fn bounded_optional<T, F>(budget: std::time::Duration, fut: F) -> Option<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    if budget.is_zero() {
        return None;
    }
    tokio::time::timeout(budget, fut).await.ok().and_then(Result::ok)
}

async fn resolve_optional_episode_context<FSeries, FNext>(
    budget: std::time::Duration,
    series_fut: FSeries,
    next_fut: FNext,
) -> (
    Option<crate::jellyfin::types::JellyfinItem>,
    Option<crate::jellyfin::types::JellyfinItem>,
)
where
    FSeries: std::future::Future<Output = Result<crate::jellyfin::types::JellyfinItem>>,
    FNext: std::future::Future<Output = Result<Option<crate::jellyfin::types::JellyfinItem>>>,
{
    if budget.is_zero() {
        return (None, None);
    }
    let (series_res, next_res) = tokio::join!(
        tokio::time::timeout(budget, series_fut),
        tokio::time::timeout(budget, next_fut),
    );
    (
        series_res.ok().and_then(|r| r.ok()),
        next_res.ok().and_then(|r| r.ok()).flatten(),
    )
}

fn next_episode_info(
    client: &JellyfinClient,
    item: &crate::jellyfin::types::JellyfinItem,
    series: Option<&crate::jellyfin::types::JellyfinItem>,
) -> NextEpisode {
    let series_id = item.series_id.clone().unwrap_or_default();
    NextEpisode {
        id: item.id.clone(),
        title: item.name.clone(),
        plot: item.overview.clone().unwrap_or_default(),
        season: item.parent_index,
        episode: item.index_number,
        series_name: item.series_name.clone().unwrap_or_default(),
        premiered: item
            .premiered
            .as_deref()
            .map(|d| d.chars().take(10).collect())
            .unwrap_or_default(),
        rating: item.community_rating.unwrap_or(0.0),
        play_count: item
            .user_data
            .as_ref()
            .and_then(|u| u.play_count)
            .unwrap_or(0),
        runtime: item.runtime_ticks.unwrap_or(0) / 10_000_000,
        show_poster: art_if(client, &series_id, series, "Primary", "Primary", 600),
        show_fanart: art_if(client, &series_id, series, "Backdrop", "Backdrop", 1280),
        show_landscape: art_if(client, &series_id, series, "Thumb", "Thumb", 800),
        show_clearart: art_if(client, &series_id, series, "Art", "Art", 800),
        show_clearlogo: art_if(client, &series_id, series, "Logo", "Logo", 800),
        thumb: art_if(client, &item.id, Some(item), "Primary", "Primary", 640),
    }
}

fn item_image_tag<'a>(
    item: Option<&'a crate::jellyfin::types::JellyfinItem>,
    tag: &str,
) -> Option<&'a str> {
    let it = item?;
    if tag == "Backdrop" {
        it.backdrop_image_tags
            .as_ref()
            .and_then(|tags| tags.iter().map(String::as_str).find(|s| !s.is_empty()))
            .or_else(|| {
                it.image_tags
                    .as_ref()
                    .and_then(|m| m.get("Backdrop"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            })
    } else {
        it.image_tags
            .as_ref()
            .and_then(|m| m.get(tag))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    }
}

fn art_if(
    client: &JellyfinClient,
    item_id: &str,
    item: Option<&crate::jellyfin::types::JellyfinItem>,
    tag: &str,
    image_type: &str,
    width: u32,
) -> String {
    if item_id.is_empty() {
        return String::new();
    }
    match item_image_tag(item, tag) {
        Some(img_tag) => client.image_url_tagged(item_id, image_type, width, Some(img_tag)),
        None => String::new(),
    }
}

fn normalize_provider_value(kind: &str, raw: &str) -> String {
    if kind == "imdb" {
        crate::jellyfin::types::normalize_imdb_id(raw)
    } else {
        raw.trim().to_string()
    }
}

fn provider_map(item: Option<&crate::jellyfin::types::JellyfinItem>) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Some(obj) = item.and_then(|i| i.provider_ids.as_ref()).and_then(|v| v.as_object()) else {
        return out;
    };
    for (key, value) in obj {
        let Some(text) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let kind = key.to_ascii_lowercase();
        out.insert(kind.clone(), normalize_provider_value(&kind, text));
    }
    out
}

/// Episode `imdb` is the series id when the series has one. Episode tvdb/tmdb stay.
fn merged_provider_ids(
    item: Option<&crate::jellyfin::types::JellyfinItem>,
    series: Option<&crate::jellyfin::types::JellyfinItem>,
    is_episode: bool,
) -> std::collections::HashMap<String, String> {
    let mut ids = provider_map(item);
    if is_episode && let Some(imdb) = provider_map(series).remove("imdb") {
        ids.insert("imdb".into(), imdb);
    }
    ids
}

/// Use the version Kodi selected. Otherwise the highest-resolution direct source.
fn pick_source<'a>(sources: &'a [MediaSource], source_id: Option<&str>) -> Option<&'a MediaSource> {
    if let Some(id) = source_id.map(str::trim).filter(|id| !id.is_empty())
        && let Some(source) = sources.iter().find(|s| s.id.eq_ignore_ascii_case(id))
    {
        return Some(source);
    }
    pick_best_source(sources)
}

/// Prefer highest-resolution DirectPlay/DirectStream source (Merge Versions / UHD).
fn pick_best_source(sources: &[MediaSource]) -> Option<&MediaSource> {
    let playable: Vec<&MediaSource> = sources.iter().filter(|s| s.is_playable()).collect();
    let pool = if playable.is_empty() { sources.iter().collect() } else { playable };
    pool.into_iter().max_by_key(|s| s.playback_rank())
}

fn stream_url_for(
    client: &JellyfinClient,
    item_id: &str,
    source: &MediaSource,
) -> Result<(String, String)> {
    if source.supports_direct_play || source.supports_direct_stream {
        if let Some(u) = &source.direct_stream_url {
            return Ok((absolutize(client.base_url(), u), "DirectStream".into()));
        }
        // Universal static stream with ApiKey for JF 12 when header can't be used by Kodi ffmpeg.
        let url = format!(
            "{}/Videos/{}/stream?Static=true&MediaSourceId={}&ApiKey={}",
            client.base_url(),
            item_id,
            urlencoding(&source.id),
            urlencoding(&client.token()),
        );
        return Ok((url, "DirectPlay".into()));
    }
    if let Some(u) = &source.transcoding_url {
        return Ok((absolutize(client.base_url(), u), "Transcode".into()));
    }
    Err(JellyError::Api(
        "no DirectPlay/DirectStream/Transcode URL available".into(),
    ))
}

fn is_text_subtitle_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "subrip" | "srt" | "vtt" | "ass" | "ssa" | "sub" | "smi" | "sami"
    )
}

fn external_subs(
    client: &JellyfinClient,
    item_id: &str,
    source: &MediaSource,
) -> Vec<SubtitleTrackInfo> {
    let Some(streams) = &source.media_streams else {
        return vec![];
    };
    streams
        .iter()
        .filter(|s| {
            s.stream_type == "Subtitle"
                && s.is_external
                && (s.is_text_subtitle
                    || s.codec
                        .as_deref()
                        .map(is_text_subtitle_codec)
                        .unwrap_or(false))
        })
        .map(|s| {
            let url = if let Some(delivery_url) = &s.delivery_url {
                absolutize(client.base_url(), delivery_url)
            } else {
                let codec = s.codec.as_deref().unwrap_or("srt");
                format!(
                    "{}/Videos/{}/{}/Subtitles/{}/Stream.{}?ApiKey={}",
                    client.base_url().trim_end_matches('/'),
                    item_id,
                    source.id,
                    s.index,
                    codec,
                    urlencoding(&client.token())
                )
            };
            SubtitleTrackInfo {
                url,
                language: s.language.clone().unwrap_or_default(),
                codec: s.codec.clone().unwrap_or_else(|| "srt".into()),
                is_default: s.is_default,
                is_forced: s.is_forced,
            }
        })
        .collect()
}

fn extract_playback_streams(streams: &[MediaStream]) -> PlaybackStreams {
    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut subtitle = Vec::new();

    for s in streams {
        if s.stream_type == "Video" {
            video.push(KodiVideoStream {
                codec: s.normalized_video_codec(),
                width: s.width.unwrap_or(0),
                height: s.height.unwrap_or(0),
                aspect: s.parsed_aspect_ratio(),
                hdr_type: s.hdr_type(),
            });
        } else if s.stream_type == "Audio" {
            audio.push(KodiAudioStream {
                codec: s.normalized_audio_codec(),
                channels: s.channels.unwrap_or(2),
                language: s.language.clone().unwrap_or_default(),
            });
        } else if s.stream_type == "Subtitle" {
            subtitle.push(KodiSubtitleStream {
                language: s.language.clone().unwrap_or_default(),
                is_default: s.is_default,
                is_forced: s.is_forced,
            });
        }
    }

    PlaybackStreams {
        video,
        audio,
        subtitle,
    }
}

fn absolutize(base: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else if path.starts_with('/') {
        format!("{}{}", base.trim_end_matches('/'), path)
    } else {
        format!("{}/{}", base.trim_end_matches('/'), path)
    }
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::types::{clean_version_name, resolution_tier, JellyfinItem};

    #[test]
    fn extract_playback_streams_parses_all_streams() {
        let streams = vec![
            MediaStream {
                stream_type: "Video".into(),
                index: 0,
                language: Some("eng".into()),
                codec: Some("hevc".into()),
                is_external: false,
                is_text_subtitle: false,
                supports_external_stream: false,
                delivery_url: None,
                is_default: true,
                is_forced: false,
                width: Some(3840),
                height: Some(2160),
                channels: None,
                aspect_ratio: Some("16:9".into()),
                profile: Some("Main 10".into()),
                video_range_type: Some("DOVIWithEL".into()),
                dv_profile: Some(serde_json::json!(7)),
            },
            MediaStream {
                stream_type: "Audio".into(),
                index: 1,
                language: Some("eng".into()),
                codec: Some("truehd".into()),
                is_external: false,
                is_text_subtitle: false,
                supports_external_stream: false,
                delivery_url: None,
                is_default: true,
                is_forced: false,
                width: None,
                height: None,
                channels: Some(8),
                aspect_ratio: None,
                profile: None,
                video_range_type: None,
                dv_profile: None,
            },
            MediaStream {
                stream_type: "Subtitle".into(),
                index: 2,
                language: Some("eng".into()),
                codec: Some("subrip".into()),
                is_external: true,
                is_text_subtitle: true,
                supports_external_stream: true,
                delivery_url: Some("/Videos/m1/Subtitles/2/Stream.srt".into()),
                is_default: false,
                is_forced: false,
                width: None,
                height: None,
                channels: None,
                aspect_ratio: None,
                profile: None,
                video_range_type: None,
                dv_profile: None,
            },
        ];

        let res = extract_playback_streams(&streams);
        assert_eq!(res.video.len(), 1);
        assert_eq!(res.audio.len(), 1);
        assert_eq!(res.subtitle.len(), 1);
        assert_eq!(res.video[0].hdr_type, "dolbyvision");
        assert_eq!(res.audio[0].channels, 8);
        assert_eq!(res.subtitle[0].language, "eng");
    }

    #[test]
    fn external_subs_only_includes_external_text_subtitles() {
        let cfg = crate::config::Config {
            server_url: "http://localhost:8096".into(),
            access_token: "token".into(),
            ..Default::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let source = MediaSource {
            id: "source1".into(),
            name: None,
            container: Some("mkv".into()),
            path: None,
            size: None,
            bitrate: None,
            supports_direct_play: true,
            supports_direct_stream: true,
            direct_stream_url: None,
            transcoding_url: None,
            default_audio_stream_index: None,
            default_subtitle_stream_index: None,
            media_streams: Some(vec![
                // 1. Internal PGS subtitle - MUST be excluded to prevent "Please wait" hang
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: 1,
                    language: Some("eng".into()),
                    codec: Some("pgssub".into()),
                    is_external: false,
                    is_text_subtitle: false,
                    supports_external_stream: true,
                    delivery_url: None,
                    is_default: false,
                    is_forced: false,
                    width: None,
                    height: None,
                    channels: None,
                    aspect_ratio: None,
                    profile: None,
                    video_range_type: None,
                    dv_profile: None,
                },
                // 2. External PGS subtitle - Graphic format, MUST be excluded
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: 2,
                    language: Some("spa".into()),
                    codec: Some("pgs".into()),
                    is_external: true,
                    is_text_subtitle: false,
                    supports_external_stream: true,
                    delivery_url: Some("/Videos/item1/source1/Subtitles/2/Stream.pgs".into()),
                    is_default: false,
                    is_forced: false,
                    width: None,
                    height: None,
                    channels: None,
                    aspect_ratio: None,
                    profile: None,
                    video_range_type: None,
                    dv_profile: None,
                },
                // 3. External SRT subtitle - Text format, MUST be included
                MediaStream {
                    stream_type: "Subtitle".into(),
                    index: 3,
                    language: Some("fra".into()),
                    codec: Some("subrip".into()),
                    is_external: true,
                    is_text_subtitle: true,
                    supports_external_stream: true,
                    delivery_url: Some("/Videos/item1/source1/Subtitles/3/Stream.srt".into()),
                    is_default: true,
                    is_forced: false,
                    width: None,
                    height: None,
                    channels: None,
                    aspect_ratio: None,
                    profile: None,
                    video_range_type: None,
                    dv_profile: None,
                },
            ]),
        };

        let subs = external_subs(&client, "item1", &source);
        assert_eq!(subs.len(), 1, "Only external text subtitles must be included");
        assert_eq!(subs[0].codec, "subrip");
        assert_eq!(subs[0].language, "fra");
        assert_eq!(subs[0].url, "http://localhost:8096/Videos/item1/source1/Subtitles/3/Stream.srt");
    }

    #[test]
    fn pick_source_uses_the_selected_version() {
        let tall = MediaSource {
            id: "uhd".into(),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                height: Some(2160),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let short = MediaSource {
            id: "hd".into(),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                height: Some(1080),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let sources = [tall, short];
        assert_eq!(pick_source(&sources, Some("HD")).unwrap().id, "hd");
        assert_eq!(pick_source(&sources, None).unwrap().id, "uhd");
    }

    #[test]
    fn version_label_formats_and_cleans_properly() {
        let s1 = MediaSource {
            id: "s1".into(),
            name: Some("2160p HEVC TrueHD Atmos DV HDR10Plus]-CiNEPHiLES".into()),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                height: Some(2160),
                codec: Some("hevc".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(s1.version_label(), "2160p HEVC TrueHD Atmos DV HDR10Plus");

        let s2 = MediaSource {
            id: "s2".into(),
            name: Some("1080p AVC TrueHD Atmos ]-CiNEPHiLES".into()),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                height: Some(1080),
                codec: Some("h264".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(s2.version_label(), "1080p AVC TrueHD Atmos");

        let s3 = MediaSource {
            id: "s3".into(),
            name: Some("[WEBDL-2160p x264 AAC ]-AMORT".into()),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                height: Some(2160),
                codec: Some("h264".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(s3.version_label(), "WEBDL-2160p x264 AAC");

        let s4 = MediaSource {
            id: "s4".into(),
            name: Some("Director's Cut".into()),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                height: Some(1080),
                codec: Some("hevc".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(s4.version_label(), "1080p Director's Cut");
        let qhd = MediaSource {
            id: "qhd".into(),
            name: Some("1440p Director's Cut".into()),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                width: Some(2560),
                height: Some(1440),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(qhd.version_label(), "1440p Director's Cut");
    }

    #[test]
    fn automatic_choice_ignores_sources_without_a_url() {
        let cropped = MediaSource {
            id: "cropped".into(),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                width: Some(1920),
                height: Some(800),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let playable = MediaSource {
            id: "playable".into(),
            transcoding_url: Some("/videos/transcode".into()),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                width: Some(1280),
                height: Some(900),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(pick_best_source(&[cropped, playable]).unwrap().id, "playable");
    }

    #[test]
    fn cropped_frame_uses_width_and_bitrate() {
        assert_eq!(resolution_tier(3840, 1600), 2160);
        assert_eq!(resolution_tier(1920, 800), 1080);
        assert_eq!(resolution_tier(0, 0), 0);
        let remux = MediaSource {
            id: "remux".into(),
            name: Some("2160p Remux".into()),
            bitrate: Some(60_000_000),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                width: Some(3840),
                height: Some(1600),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let web = MediaSource {
            id: "web".into(),
            name: Some("2160p WEB-DL".into()),
            bitrate: Some(15_000_000),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                width: Some(3840),
                height: Some(2160),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(pick_best_source(&[web.clone(), remux.clone()]).unwrap().id, "remux");
        assert_eq!(
            clean_version_name("Show - S01E01 - Ep [ WEBDL-2160p x265 EAC3 DV HDR10]-FLUX"),
            "WEBDL-2160p x265 EAC3 DV HDR10"
        );
        assert_eq!(clean_version_name("Director's Cut"), "Director's Cut");
    }

    #[test]
    fn automatic_choice_prefers_direct_stream_over_higher_tier_transcode() {
        let direct = MediaSource {
            id: "direct".into(),
            supports_direct_stream: true,
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                width: Some(1920),
                height: Some(800),
                video_range_type: Some("HDR10".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let transcode = MediaSource {
            id: "transcode".into(),
            transcoding_url: Some("/video/transcode".into()),
            media_streams: Some(vec![MediaStream {
                stream_type: "Video".into(),
                width: Some(3840),
                height: Some(2160),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let sources = [transcode, direct];
        let selected = pick_best_source(&sources).unwrap();
        assert_eq!(selected.id, "direct");
        assert_eq!(selected.resolution_tier(), 1080);
        assert_eq!(selected.hdr_label(), "hdr10");
    }

    #[test]
    fn default_track_indices_prefer_default_streams() {
        let streams = vec![
            MediaStream {
                stream_type: "Audio".into(),
                index: 1,
                is_default: false,
                ..Default::default()
            },
            MediaStream {
                stream_type: "Audio".into(),
                index: 2,
                is_default: true,
                ..Default::default()
            },
            MediaStream {
                stream_type: "Subtitle".into(),
                index: 3,
                is_default: false,
                ..Default::default()
            },
        ];
        assert_eq!(default_audio_stream_index(&streams), Some(2));
        assert_eq!(default_subtitle_stream_index(&streams), None);
        let mut with_sub = streams;
        with_sub[2].is_default = true;
        assert_eq!(default_subtitle_stream_index(&with_sub), Some(3));
    }

    #[test]
    fn track_hints_are_derived_only_from_the_matching_media_source() {
        let item = JellyfinItem {
            media_streams: Some(vec![MediaStream {
                stream_type: "Audio".into(),
                index: 9,
                is_default: true,
                ..Default::default()
            }]),
            media_sources: Some(vec![
                MediaSource {
                    id: "src-1".into(),
                    media_streams: Some(vec![MediaStream {
                        stream_type: "Audio".into(),
                        index: 4,
                        is_default: true,
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                MediaSource {
                    id: "src-2".into(),
                    media_streams: Some(vec![MediaStream {
                        stream_type: "Audio".into(),
                        index: 5,
                        is_default: true,
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                MediaSource {
                    id: "src-defaults".into(),
                    default_audio_stream_index: Some(7),
                    default_subtitle_stream_index: Some(-1),
                    media_streams: Some(vec![MediaStream {
                        stream_type: "Audio".into(),
                        index: 6,
                        is_default: true,
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        assert_eq!(source_track_indices(&item, None), (None, None));
        assert_eq!(source_track_indices(&item, Some("  ")), (None, None));
        assert_eq!(source_track_indices(&item, Some("missing")), (None, None));
        assert_eq!(source_track_indices(&item, Some("src-1")), (Some(4), None));
        assert_eq!(source_track_indices(&item, Some("SRC-2")), (Some(5), None));
        assert_eq!(
            source_track_indices(&item, Some("src-defaults")),
            (Some(7), Some(-1))
        );
    }

    #[tokio::test]
    async fn slow_item_metadata_starts_playback_info_early_and_keeps_resume() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let test_start = std::time::Instant::now();
        let playback_at = std::sync::Arc::new(std::sync::Mutex::new(None));
        let playback_at_srv = std::sync::Arc::clone(&playback_at);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let playback_at_srv = std::sync::Arc::clone(&playback_at_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    let (status, body) = if path.contains("/PlaybackInfo") {
                        *playback_at_srv.lock().unwrap() =
                            Some(test_start.elapsed());
                        (
                            "200 OK",
                            r#"{"MediaSources":[{"Id":"src","SupportsDirectPlay":true,"DirectStreamUrl":"/Videos/late-item/stream"}],"PlaySessionId":"ps"}"#.to_string(),
                        )
                    } else if path.contains("/MediaSegments/") {
                        ("200 OK", r#"{"Items":[]}"#.to_string())
                    } else if path.contains("/Users/u1/Items/late-item") {
                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                        (
                            "200 OK",
                            r#"{"Id":"late-item","Name":"Late Movie","Type":"Movie","RunTimeTicks":54000000000,"UserData":{"PlaybackPositionTicks":5000000000}}"#.to_string(),
                        )
                    } else {
                        ("200 OK", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let cfg = crate::config::Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Default::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let resolved = resolve_play(&client, None, "late-item", None).await.unwrap();
        let playback_elapsed = playback_at.lock().unwrap().expect("PlaybackInfo request");
        assert!(
            playback_elapsed < std::time::Duration::from_millis(600),
            "PlaybackInfo must start before the slow item metadata completes: {playback_elapsed:?}"
        );
        assert_eq!(resolved.resume_pos_secs, 500);
        assert_eq!(resolved.title, "Late Movie");
        srv.abort();
    }

    #[tokio::test]
    async fn final_resume_pos_rereads_cw_cache_and_falls_back_to_item() {
        let state = std::sync::Arc::new(crate::state::AppState::with_tuning(
            crate::state::Tuning::default(),
        ));
        let item = JellyfinItem {
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: None,
                played: false,
                position_ticks: Some(5_000_000_000),
                last_played: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            final_resume_pos_secs(Some(&state), "late-item", Some(&item)).await,
            500
        );
        state.widgets.write().await.insert(
            "continue_watching".into(),
            serde_json::json!([{
                "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=late-item",
                "resume_pos": 100
            }]),
        );
        assert_eq!(
            final_resume_pos_secs(Some(&state), "late-item", Some(&item)).await,
            100
        );
        state.widgets.write().await.insert(
            "continue_watching".into(),
            serde_json::json!([{
                "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=late-item",
                "resume_pos": 200
            }]),
        );
        assert_eq!(
            final_resume_pos_secs(Some(&state), "late-item", Some(&item)).await,
            200
        );
    }

    #[test]
    fn provider_ids_keep_item_imdb_if_series_is_missing_or_inapplicable() {
        let item = JellyfinItem {
            provider_ids: Some(serde_json::json!({
                "IMDb": " 000124 ",
                "TVDB": " 789 ",
                "TMDB": "  ",
                "Other": 42
            })),
            ..Default::default()
        };
        let series = JellyfinItem {
            provider_ids: Some(serde_json::json!({"IMDb": "tt999"})),
            ..Default::default()
        };
        let expected = std::collections::HashMap::from([
            ("imdb".into(), "tt000124".into()),
            ("tvdb".into(), "789".into()),
        ]);
        assert_eq!(merged_provider_ids(Some(&item), None, true), expected);
        assert_eq!(merged_provider_ids(Some(&item), Some(&series), false), expected);
    }

    #[test]
    fn next_episode_preserves_special_number_and_only_advertises_present_series_art() {
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();
        let series = JellyfinItem {
            image_tags: Some(serde_json::Map::from_iter([("Logo".into(), "logo".into())])),
            backdrop_image_tags: Some(vec!["backdrop".into()]),
            ..Default::default()
        };
        let episode: JellyfinItem = serde_json::from_value(serde_json::json!({
            "Id": "ep-2", "Name": "Special", "Overview": "The second special",
            "ParentIndexNumber": 0, "IndexNumber": 2, "SeriesId": "show",
            "SeriesName": "Example Show", "PremiereDate": "2026-08-01T12:00:00Z",
            "RunTimeTicks": 905_000_000, "CommunityRating": 8.5,
            "UserData": {"PlayCount": 1}
        }))
        .unwrap();

        let info = next_episode_info(&client, &episode, Some(&series));
        assert_eq!(info.id, "ep-2");
        assert_eq!(info.title, "Special");
        assert_eq!(info.plot, "The second special");
        assert_eq!(info.series_name, "Example Show");
        assert_eq!((info.season, info.episode), (Some(0), Some(2)));
        assert_eq!(info.premiered, "2026-08-01");
        assert_eq!((info.runtime, info.play_count, info.rating), (90, 1, 8.5));
        assert_eq!(
            info.show_fanart,
            client.image_url_tagged("show", "Backdrop", 1280, Some("backdrop"))
        );
        assert_eq!(
            info.show_clearlogo,
            client.image_url_tagged("show", "Logo", 800, Some("logo"))
        );
        assert!(info.show_poster.is_empty());
        assert!(info.thumb.is_empty());

        let mut tagged_episode = episode;
        tagged_episode.image_tags = Some(serde_json::Map::from_iter([("Primary".into(), "ep-p".into())]));
        let tagged_info = next_episode_info(&client, &tagged_episode, Some(&series));
        assert_eq!(
            tagged_info.thumb,
            client.image_url_tagged("ep-2", "Primary", 640, Some("ep-p"))
        );
    }

    #[test]
    fn episode_unique_ids_keep_episode_tvdb_and_series_imdb() {
        let episode = JellyfinItem {
            provider_ids: Some(serde_json::json!({"Imdb": "tt999", "Tvdb": "555", "Tmdb": "4"})),
            ..Default::default()
        };
        let series = JellyfinItem {
            provider_ids: Some(serde_json::json!({"Imdb": "TT0944947", "Tvdb": "9", "Tmdb": "8"})),
            ..Default::default()
        };
        let ids = merged_provider_ids(Some(&episode), Some(&series), true);
        assert_eq!(ids.get("imdb").map(String::as_str), Some("tt0944947"));
        assert_eq!(ids.get("tvdb").map(String::as_str), Some("555"));
        assert_eq!(ids.get("tmdb").map(String::as_str), Some("4"));
    }

    #[tokio::test]
    async fn optional_episode_context_respects_remaining_caller_budget() {
        use std::time::Duration;

        assert_eq!(
            optional_episode_budget(Duration::from_secs(27), Duration::from_secs(24), Duration::from_secs(5)),
            Duration::ZERO
        );
        assert_eq!(
            optional_episode_budget(Duration::from_secs(22), Duration::from_secs(24), Duration::from_secs(5)),
            Duration::from_secs(2)
        );

        let ep = JellyfinItem {
            id: "next-ep".into(),
            ..Default::default()
        };
        let show = JellyfinItem {
            id: "show".into(),
            ..Default::default()
        };

        // Delayed next-episode request exceeding budget returns None while fast series survives.
        let (s_slow, n_slow) = resolve_optional_episode_context(
            Duration::from_millis(20),
            async { Ok(show.clone()) },
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(Some(ep.clone()))
            },
        )
        .await;
        assert!(s_slow.is_some() && n_slow.is_none());

        // Fast next-episode lookup survives a stalled series request.
        let (s_stalled, n_fast) = resolve_optional_episode_context(
            Duration::from_millis(20),
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(show.clone())
            },
            async { Ok(Some(ep.clone())) },
        )
        .await;
        assert!(s_stalled.is_none());
        assert_eq!(n_fast.unwrap().id, "next-ep");

        // Fast request within budget returns both.
        let (s_fast, n_fast) = resolve_optional_episode_context(
            Duration::from_millis(200),
            async { Ok(show) },
            async { Ok(Some(ep)) },
        )
        .await;
        assert_eq!(s_fast.unwrap().id, "show");
        assert_eq!(n_fast.unwrap().id, "next-ep");
    }

    #[tokio::test]
    async fn bounded_optional_drops_late_or_expired_lookups() {
        use std::time::Duration;

        let fast = bounded_optional(Duration::from_millis(50), async {
            Ok::<_, JellyError>(7)
        })
        .await;
        assert_eq!(fast, Some(7));

        let slow = bounded_optional(Duration::from_millis(20), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok::<_, JellyError>(7)
        })
        .await;
        assert!(slow.is_none());

        let expired = bounded_optional(Duration::ZERO, async {
            Ok::<_, JellyError>(7)
        })
        .await;
        assert!(expired.is_none());
    }
}
