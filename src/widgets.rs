use crate::error::Result;
use crate::jellyfin::JellyfinClient;
use crate::jellyfin::types::JellyfinItem;
use crate::state::{AppState, WidgetScope};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tracing::info;

const WIDGET_FIELDS: &str = "PrimaryImageAspectRatio,DateCreated,Overview,PremiereDate,ProductionYear,RunTimeTicks,UserData,SeriesId,SeriesName,ParentIndexNumber,IndexNumber,MediaStreams,Genres,Studios,People,OfficialRating,CommunityRating,ProviderIds,Taglines,SortName";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KodiStreamDetails {
    pub video: Option<KodiVideoStream>,
    pub audio: Option<KodiAudioStream>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KodiVideoStream {
    pub codec: String,
    pub width: i32,
    pub height: i32,
    pub aspect: f64,
    pub hdr_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KodiAudioStream {
    pub codec: String,
    pub channels: i32,
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KodiCastMember {
    pub name: String,
    pub role: String,
    pub order: i32,
    pub thumbnail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KodiWidgetItem {
    pub title: String,
    pub plot: String,
    pub year: i32,
    pub duration: i64,
    pub resume_pos: i64,
    pub media_type: String,
    pub plugin_url: String,
    pub is_folder: bool,
    pub is_playable: bool,
    pub sort_ts: String,
    pub art: KodiArt,
    pub streams: Option<KodiStreamDetails>,
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub mpaa: String,
    pub community_rating: f64,
    pub sort_title: String,
    pub tagline: String,
    pub cast: Vec<KodiCastMember>,
    pub unique_ids: std::collections::HashMap<String, String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KodiArt {
    pub poster: String,
    pub fanart: String,
    pub thumb: String,
}

/// Coalesced rebuild. If another refresh is already running, the strongest
/// requested scope is queued and handled by the running leader exactly once.
pub async fn request_widget_refresh(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
) {
    let Some(mut scope) = state.begin_widget_refresh(scope).await else {
        return;
    };
    loop {
        if let Err(e) = refresh_widgets(client, state, scope).await {
            tracing::warn!("widget refresh ({scope:?}) failed: {e}");
        }
        match state.next_widget_refresh().await {
            Some(next) => scope = next,
            None => break,
        }
    }
}

/// Rebuild widgets now, waiting for any in-flight refresh first. Used where the
/// caller must return with fresh data (manual refresh, startup, full sync).
pub async fn refresh_widgets_now(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
) -> Result<()> {
    let scope = state.begin_widget_refresh_wait(scope).await;
    let mut result = refresh_widgets(client, state, scope).await;
    while let Some(next) = state.next_widget_refresh().await {
        if let Err(e) = refresh_widgets(client, state, next).await {
            result = Err(e);
        }
    }
    result
}

/// Stop fast path. `resume` + `next_up` are enough to show the next episode, and
/// the typed resume list keeps the matching in-progress widget current. Nothing
/// library-derived is touched; the caller queues a coalesced `UserData` rebuild
/// afterwards for everything else.
pub async fn refresh_stop_critical(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    item_type: Option<&str>,
) -> Result<()> {
    let typed = match item_type {
        Some("Episode") => Some(("Episode", "episode")),
        Some("Movie") => Some(("Movie", "movie")),
        _ => None,
    };
    let started = std::time::Instant::now();

    let (resume, nextup, typed_env) = tokio::try_join!(
        client.resume(20, WIDGET_FIELDS),
        client.next_up(20, WIDGET_FIELDS),
        async {
            match typed {
                Some((include, _)) => client
                    .resume_typed(include, 20, WIDGET_FIELDS)
                    .await
                    .map(Some),
                None => Ok(None),
            }
        },
    )?;

    let nextup_items = to_widgets(client, nextup.items.clone());
    let cw = merge_continue_watching(client, resume.items, nextup.items);
    let typed_items = match (typed_env, typed) {
        (Some(env), Some((_, media_type))) => {
            Some((media_type, typed_widgets(client, env, media_type)))
        }
        _ => None,
    };

    let mut map = state.widgets.write().await;
    let cw_value = serde_json::to_value(&cw)?;
    map.insert("continue_watching".into(), cw_value.clone());
    map.insert("resume".into(), cw_value);
    let nextup_value = serde_json::to_value(&nextup_items)?;
    map.insert("next_up".into(), nextup_value.clone());
    map.insert("tv_next_up".into(), nextup_value);
    if let Some((media_type, items)) = &typed_items {
        let value = serde_json::to_value(items)?;
        if *media_type == "episode" {
            map.insert("in_progress_episodes".into(), value.clone());
            map.insert("tv_in_progress".into(), value);
        } else {
            map.insert("in_progress_movies".into(), value.clone());
            map.insert("movies_in_progress".into(), value);
        }
    }
    drop(map);

    info!(
        item_type = item_type.unwrap_or(""),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "widgets fast-path refreshed"
    );
    Ok(())
}

/// Rebuild the widget map. `UserData` covers everything that can change on a
/// playback/favorite userdata event; `Full` additionally rebuilds the widgets
/// derived from the library itself (all BoxSets, People), which only change on
/// library events.
async fn refresh_widgets(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
) -> Result<()> {
    let (
        resume,
        nextup,
        in_prog_movies,
        in_prog_eps,
        movies,
        episodes,
        fav_movies,
        fav_shows,
        fav_collections,
    ) = tokio::try_join!(
        client.resume(20, WIDGET_FIELDS),
        client.next_up(20, WIDGET_FIELDS),
        refresh_resume_typed(client, "Movie", "movie"),
        refresh_resume_typed(client, "Episode", "episode"),
        refresh_latest(client, "Movie", "movie"),
        refresh_latest(client, "Episode", "episode"),
        refresh_filtered(
            client,
            "Movie",
            "IsFavorite",
            "SortName",
            "Ascending",
            "movie"
        ),
        refresh_filtered(
            client,
            "Series",
            "IsFavorite",
            "SortName",
            "Ascending",
            "tvshow"
        ),
        refresh_filtered(
            client,
            "BoxSet",
            "IsFavorite",
            "SortName",
            "Ascending",
            "set"
        ),
    )?;

    let (collections, people) = match scope {
        WidgetScope::Full => {
            let (collections, people) =
                tokio::try_join!(refresh_boxsets(client), refresh_people(client))?;
            (Some(collections), Some(people))
        }
        WidgetScope::UserData => (None, None),
    };

    let (random_movies, random_shows, unplayed) = tokio::try_join!(
        refresh_filtered(client, "Movie", "", "Random", "Ascending", "movie"),
        refresh_filtered(client, "Series", "", "Random", "Ascending", "tvshow"),
        refresh_filtered(
            client,
            "Movie",
            "IsUnplayed",
            "DateCreated",
            "Descending",
            "movie"
        ),
    )?;

    let cw = merge_continue_watching(client, resume.items, nextup.items.clone());
    let nextup_items = to_widgets(client, nextup.items);

    let mut fav_all = fav_movies.clone();
    fav_all.extend(fav_shows.iter().cloned());

    let mut random_all = random_movies.clone();
    random_all.extend(random_shows.iter().cloned());

    let mut recent_all = movies.clone();
    recent_all.extend(episodes.iter().cloned());
    recent_all.sort_by(|a, b| b.sort_ts.cmp(&a.sort_ts));
    recent_all.truncate(20);

    let mut map = state.widgets.write().await;
    map.insert("continue_watching".into(), serde_json::to_value(&cw)?);
    map.insert(
        "in_progress_movies".into(),
        serde_json::to_value(&in_prog_movies)?,
    );
    map.insert(
        "in_progress_episodes".into(),
        serde_json::to_value(&in_prog_eps)?,
    );
    map.insert("next_up".into(), serde_json::to_value(&nextup_items)?);
    map.insert(
        "recently_added_movies".into(),
        serde_json::to_value(&movies)?,
    );
    map.insert(
        "recently_added_episodes".into(),
        serde_json::to_value(&episodes)?,
    );
    map.insert(
        "favorites_movies".into(),
        serde_json::to_value(&fav_movies)?,
    );
    map.insert("favorites_shows".into(), serde_json::to_value(&fav_shows)?);
    map.insert("favorites_all".into(), serde_json::to_value(&fav_all)?);
    map.insert(
        "favorite_collections".into(),
        serde_json::to_value(&fav_collections)?,
    );
    if let Some(collections) = &collections {
        map.insert("collections".into(), serde_json::to_value(collections)?);
    }
    if let Some(people) = &people {
        map.insert("cast".into(), serde_json::to_value(people)?);
    }

    // Aliases matching JellyCon / Arctic widget names.
    map.insert("recent_movies".into(), serde_json::to_value(&movies)?);
    map.insert("recent_episodes".into(), serde_json::to_value(&episodes)?);
    map.insert(
        "movies_in_progress".into(),
        serde_json::to_value(&in_prog_movies)?,
    );
    map.insert("tv_in_progress".into(), serde_json::to_value(&in_prog_eps)?);
    map.insert("tv_next_up".into(), serde_json::to_value(&nextup_items)?);
    map.insert("favorites".into(), serde_json::to_value(&fav_all)?);
    map.insert("resume".into(), serde_json::to_value(&cw)?);

    map.insert(
        "random_movies".into(),
        serde_json::to_value(&random_movies)?,
    );
    map.insert(
        "random_tvshows".into(),
        serde_json::to_value(&random_shows)?,
    );
    map.insert("random_all".into(), serde_json::to_value(&random_all)?);
    map.insert("recent_all".into(), serde_json::to_value(&recent_all)?);
    // Recommendations reuse the random movie list instead of fetching it twice.
    map.insert(
        "movie_recommendations".into(),
        serde_json::to_value(&random_movies)?,
    );
    map.insert("unplayed_movies".into(), serde_json::to_value(&unplayed)?);

    info!(
        ?scope,
        "widgets refreshed cw={} in_prog_m={} in_prog_e={} nextup={} movies={} episodes={} fav_m={} fav_s={} coll={} fav_coll={}",
        cw.len(),
        in_prog_movies.len(),
        in_prog_eps.len(),
        nextup_items.len(),
        movies.len(),
        episodes.len(),
        fav_movies.len(),
        fav_shows.len(),
        collections.as_ref().map_or(0, Vec::len),
        fav_collections.len()
    );
    Ok(())
}

fn to_widgets(client: &JellyfinClient, items: Vec<JellyfinItem>) -> Vec<KodiWidgetItem> {
    items.iter().map(|it| to_widget(client, it)).collect()
}

fn typed_widgets(
    client: &JellyfinClient,
    env: crate::jellyfin::types::ItemsEnvelope,
    media_type: &str,
) -> Vec<KodiWidgetItem> {
    env.items
        .into_iter()
        .map(|it| {
            let mut w = to_widget(client, &it);
            w.media_type = media_type.into();
            w
        })
        .collect()
}

/// Merge `resume` + `next_up` into the Continue Watching widget: one entry per
/// series, newest first. Shared by the full refresh and the stop fast path so
/// both produce identical shapes.
fn merge_continue_watching(
    client: &JellyfinClient,
    resume: Vec<JellyfinItem>,
    nextup: Vec<JellyfinItem>,
) -> Vec<KodiWidgetItem> {
    let mut seen_ids = FxHashSet::default();
    let mut seen_series = FxHashSet::default();
    let mut merged = Vec::with_capacity(25);

    for raw in resume.into_iter().chain(nextup) {
        if !seen_ids.insert(raw.id.clone()) {
            continue;
        }
        if let Some(sid) = &raw.series_id
            && !seen_series.insert(sid.clone())
        {
            continue;
        }
        merged.push(to_widget(client, &raw));
    }

    merged.sort_by(|a, b| b.sort_ts.cmp(&a.sort_ts));
    merged.truncate(20);
    merged
}

async fn refresh_resume_typed(
    client: &JellyfinClient,
    include: &str,
    media_type: &str,
) -> Result<Vec<KodiWidgetItem>> {
    let env = client.resume_typed(include, 20, WIDGET_FIELDS).await?;
    Ok(typed_widgets(client, env, media_type))
}

async fn refresh_latest(
    client: &JellyfinClient,
    include: &str,
    media_type: &str,
) -> Result<Vec<KodiWidgetItem>> {
    let items = client.latest(include, 20, WIDGET_FIELDS).await?;
    Ok(items
        .into_iter()
        .filter(|it| it.item_type == include)
        .map(|it| {
            let mut w = to_widget(client, &it);
            w.media_type = media_type.into();
            w.is_folder = false;
            w.is_playable = true;
            w.plugin_url = format!("plugin://plugin.video.jellykodi/?mode=play&id={}", it.id);
            w
        })
        .collect())
}

/// Every BoxSet, not the 40-item widget page used for movies and shows.
async fn refresh_boxsets(client: &JellyfinClient) -> Result<Vec<KodiWidgetItem>> {
    const PAGE: u32 = 200;
    let mut start = 0u32;
    let mut out = Vec::new();
    loop {
        let env = client
            .items_filtered(
                "BoxSet",
                "",
                "SortName",
                "Ascending",
                PAGE,
                start,
                WIDGET_FIELDS,
            )
            .await?;
        let n = env.items.len() as u32;
        out.extend(env.items.into_iter().map(|it| {
            let mut w = to_widget(client, &it);
            w.media_type = "set".into();
            w
        }));
        if n < PAGE || start >= 10_000 {
            break;
        }
        start += PAGE;
    }
    Ok(out)
}

async fn refresh_filtered(
    client: &JellyfinClient,
    include: &str,
    filters: &str,
    sort_by: &str,
    sort_order: &str,
    media_type: &str,
) -> Result<Vec<KodiWidgetItem>> {
    let env = client
        .items_filtered(include, filters, sort_by, sort_order, 40, 0, WIDGET_FIELDS)
        .await?;
    Ok(env
        .items
        .into_iter()
        .map(|it| {
            let mut w = to_widget(client, &it);
            w.media_type = media_type.into();
            w
        })
        .collect())
}

pub async fn search_items(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    term: &str,
) -> Result<Vec<KodiWidgetItem>> {
    if let Some(paths) = state.library_paths.read().await.clone() {
        let term_owned = term.to_string();
        let local = tokio::task::spawn_blocking(move || {
            let videos = crate::sync::find_or_create_myvideos_path(&paths.kodi_db_dir)?;
            crate::sync::schema::search_local(&videos, &paths.map_db_path, &term_owned, 40)
        })
        .await
        .map_err(|e| crate::error::JellyError::Other(format!("search join: {e}")))?;
        match local {
            Ok(hits) if !hits.is_empty() => {
                return Ok(hits
                    .into_iter()
                    .map(|h| local_to_widget(client, h))
                    .collect());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("local search unavailable, using Jellyfin: {e}"),
        }
    }
    let env = client
        .search(
            term,
            "Movie,Series,Episode",
            40,
            "Overview,ProductionYear,UserData,SeriesName,ParentIndexNumber,IndexNumber",
        )
        .await?;
    Ok(env
        .items
        .into_iter()
        .map(|it| to_widget(client, &it))
        .collect())
}

fn local_to_widget(client: &JellyfinClient, hit: crate::sync::schema::LocalHit) -> KodiWidgetItem {
    let folder = hit.kind == "tvshow";
    let playable = hit.kind == "movie" || hit.kind == "episode";
    let url = if playable {
        format!(
            "plugin://plugin.video.jellykodi/?mode=play&id={}",
            hit.jellyfin_id
        )
    } else if hit.kind == "tvshow" {
        format!(
            "plugin://plugin.video.jellykodi/?mode=browse&id={}",
            hit.jellyfin_id
        )
    } else {
        format!(
            "plugin://plugin.video.jellykodi/?mode=search&q={}",
            urlencoding_min(&hit.title)
        )
    };
    KodiWidgetItem {
        title: hit.title,
        plot: hit.plot,
        year: hit.year,
        duration: 0,
        resume_pos: 0,
        media_type: match hit.kind.as_str() {
            "episode" => "episode".into(),
            "tvshow" => "tvshow".into(),
            _ => "movie".into(),
        },
        plugin_url: url,
        is_folder: folder,
        is_playable: playable,
        sort_ts: String::new(),
        art: KodiArt {
            poster: client.image_url(&hit.jellyfin_id, "Primary", 600),
            fanart: client.image_url(&hit.jellyfin_id, "Backdrop", 1280),
            thumb: client.image_url(&hit.jellyfin_id, "Primary", 640),
        },
        streams: None,
        genres: Vec::new(),
        studios: Vec::new(),
        mpaa: String::new(),
        community_rating: 0.0,
        sort_title: String::new(),
        tagline: String::new(),
        cast: Vec::new(),
        unique_ids: std::collections::HashMap::new(),
        season: None,
        episode: None,
        series_id: None,
        series_name: None,
    }
}

fn urlencoding_min(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn refresh_people(client: &JellyfinClient) -> Result<Vec<KodiWidgetItem>> {
    match client.persons(20).await {
        Ok(env) => Ok(env
            .items
            .into_iter()
            .map(|it| to_widget(client, &it))
            .collect()),
        Err(e) => {
            tracing::warn!("people widget skipped: {e}");
            Ok(Vec::new())
        }
    }
}

/// Expand a BoxSet / Series / Season into playable (or nested folder) children.
pub async fn browse_items(client: &JellyfinClient, parent_id: &str) -> Result<Vec<KodiWidgetItem>> {
    // Prefer movies (boxsets); fall back to seasons then episodes for series.
    let movies = client
        .items_by_parent(parent_id, "Movie", 200, WIDGET_FIELDS)
        .await?;
    if !movies.items.is_empty() {
        return Ok(movies
            .items
            .into_iter()
            .map(|it| to_widget(client, &it))
            .collect());
    }
    let seasons = client
        .items_by_parent(parent_id, "Season", 100, WIDGET_FIELDS)
        .await?;
    if !seasons.items.is_empty() {
        return Ok(seasons
            .items
            .into_iter()
            .map(|it| to_widget(client, &it))
            .collect());
    }
    let episodes = client
        .items_by_parent(parent_id, "Episode", 200, WIDGET_FIELDS)
        .await?;
    Ok(episodes
        .items
        .into_iter()
        .map(|it| to_widget(client, &it))
        .collect())
}

fn to_widget(client: &JellyfinClient, raw: &JellyfinItem) -> KodiWidgetItem {
    let title = match (&raw.series_name, raw.parent_index, raw.index_number) {
        (Some(s), Some(se), Some(ep)) => format!("{} - S{:02}E{:02} - {}", s, se, ep, raw.name),
        _ => raw.name.clone(),
    };
    let duration = raw.runtime_ticks.unwrap_or(0) / 10_000_000;
    let resume_pos = raw
        .user_data
        .as_ref()
        .and_then(|u| u.position_ticks)
        .unwrap_or(0)
        / 10_000_000;
    let sort_ts = raw
        .user_data
        .as_ref()
        .and_then(|u| u.last_played.clone())
        .or_else(|| raw.date_created.clone())
        .unwrap_or_default();
    let poster_id = raw.series_id.as_deref().unwrap_or(&raw.id);
    let is_person = raw.item_type == "Person";
    let is_folder = is_person
        || matches!(
            raw.item_type.as_str(),
            "Series" | "BoxSet" | "Season" | "Folder"
        );
    let is_playable = !is_folder && matches!(raw.item_type.as_str(), "Movie" | "Episode");
    let streams = raw
        .media_streams
        .as_deref()
        .and_then(extract_stream_details);

    let genres = raw.genres.clone().unwrap_or_default();
    let studios = raw
        .studios
        .as_ref()
        .map(|sts| sts.iter().map(|s| s.name.clone()).collect())
        .unwrap_or_default();
    let mpaa = raw.mpaa.clone().unwrap_or_default();
    let community_rating = raw.community_rating.unwrap_or(0.0);
    let sort_title = raw
        .sort_name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| raw.name.clone());
    let tagline = raw.tagline();

    let mut cast = Vec::new();
    if let Some(people) = &raw.people {
        for (idx, p) in people.iter().take(15).enumerate() {
            cast.push(KodiCastMember {
                name: p.name.clone(),
                role: p.role.clone().unwrap_or_default(),
                order: idx as i32,
                thumbnail: p
                    .id
                    .as_deref()
                    .map(|id| client.image_url(id, "Primary", 300))
                    .unwrap_or_default(),
            });
        }
    }

    let mut unique_ids = std::collections::HashMap::new();
    if let Some(ids) = &raw.provider_ids
        && let Some(obj) = ids.as_object()
    {
        for (k, v) in obj {
            if let Some(val_str) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let kind = k.to_ascii_lowercase();
                let value = if kind == "imdb" {
                    crate::jellyfin::types::normalize_imdb_id(val_str)
                } else {
                    val_str.to_string()
                };
                unique_ids.insert(kind, value);
            }
        }
    }

    KodiWidgetItem {
        title,
        plot: raw.overview.clone().unwrap_or_default(),
        year: raw.year.unwrap_or(0),
        duration,
        resume_pos,
        media_type: match raw.item_type.as_str() {
            "Episode" => "episode".into(),
            "Series" => "tvshow".into(),
            "Season" => "season".into(),
            "BoxSet" => "set".into(),
            "Person" => "video".into(),
            _ => "movie".into(),
        },
        plugin_url: if is_person {
            format!(
                "plugin://plugin.video.jellykodi/?mode=search&q={}",
                urlencoding_min(&raw.name)
            )
        } else if is_playable {
            format!("plugin://plugin.video.jellykodi/?mode=play&id={}", raw.id)
        } else {
            format!("plugin://plugin.video.jellykodi/?mode=browse&id={}", raw.id)
        },
        is_folder,
        is_playable,
        sort_ts,
        art: KodiArt {
            poster: client.image_url(poster_id, "Primary", 600),
            fanart: client.image_url(poster_id, "Backdrop", 1280),
            thumb: client.image_url(&raw.id, "Primary", 640),
        },
        streams,
        genres,
        studios,
        mpaa,
        community_rating,
        sort_title,
        tagline,
        cast,
        unique_ids,
        season: raw.parent_index,
        episode: raw.index_number,
        series_id: raw.series_id.clone(),
        series_name: raw.series_name.clone(),
    }
}

fn extract_stream_details(
    streams: &[crate::jellyfin::types::MediaStream],
) -> Option<KodiStreamDetails> {
    let mut video = None;
    let mut audio = None;

    for s in streams {
        if video.is_none() && s.stream_type == "Video" {
            let codec = s.normalized_video_codec();
            let width = s.width.unwrap_or(0);
            let height = s.height.unwrap_or(0);
            let aspect = s.parsed_aspect_ratio();
            let hdr_type = s.hdr_type();
            video = Some(KodiVideoStream {
                codec,
                width,
                height,
                aspect,
                hdr_type,
            });
        } else if s.stream_type == "Audio" && (audio.is_none() || s.is_default) {
            let codec = s.normalized_audio_codec();
            let channels = s.channels.unwrap_or(2);
            let language = s.language.clone().unwrap_or_default();
            audio = Some(KodiAudioStream {
                codec,
                channels,
                language,
            });
        }
    }

    if video.is_some() || audio.is_some() {
        Some(KodiStreamDetails { video, audio })
    } else {
        None
    }
}

pub async fn widget_payload(state: &Arc<AppState>, name: &str) -> Value {
    state
        .widgets
        .read()
        .await
        .get(name)
        .cloned()
        .unwrap_or_else(|| Value::Array(vec![]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::types::{JellyfinItem, UserData};

    #[test]
    fn merge_dedupes_series() {
        let mut seen = FxHashSet::default();
        assert!(seen.insert("s1".to_string()));
        assert!(!seen.insert("s1".to_string()));
        let _ = UserData {
            play_count: None,
            played: false,
            position_ticks: Some(10),
            last_played: Some("2026-01-01".into()),
        };
        let _ = JellyfinItem {
            id: "1".into(),
            name: "x".into(),
            item_type: "Episode".into(),
            overview: None,
            year: None,
            premiered: None,
            date_created: None,
            runtime_ticks: None,
            mpaa: None,
            community_rating: None,
            genres: None,
            studios: None,
            people: None,
            user_data: None,
            series_id: Some("s".into()),
            series_name: None,
            parent_id: None,
            season_id: None,
            parent_index: None,
            index_number: None,
            provider_ids: None,
            media_sources: None,
            media_source_count: None,
            media_streams: None,
            primary_version_id: None,
            ..Default::default()
        };
    }

    #[test]
    fn widget_uses_jellyfin_sort_title_tagline_and_normalized_provider_ids() {
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();
        let mut movie: JellyfinItem = serde_json::from_value(serde_json::json!({
            "Id": "movie",
            "Name": "The Movie",
            "Type": "Movie",
            "SortName": "Movie, The",
            "Taglines": ["  ", "  A tagline  ", "Second tagline"],
            "ProviderIds": {"IMDB": " 123 ", "Tmdb": " 456 ", "Tvdb": " ", "Other": 42}
        }))
        .unwrap();

        let widget = to_widget(&client, &movie);
        assert_eq!(widget.sort_title, "Movie, The");
        assert_eq!(widget.tagline, "A tagline");
        assert_eq!(widget.unique_ids.len(), 2);
        assert_eq!(widget.unique_ids["imdb"], "tt123");
        assert_eq!(widget.unique_ids["tmdb"], "456");

        movie.sort_name = Some("   ".into());
        movie.taglines = Some(vec![" ".into()]);
        let widget = to_widget(&client, &movie);
        assert_eq!(widget.sort_title, "The Movie");
        assert!(widget.tagline.is_empty());
    }

    #[test]
    fn extract_stream_details_parses_video_and_audio() {
        let streams = vec![
            crate::jellyfin::types::MediaStream {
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
            crate::jellyfin::types::MediaStream {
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
                profile: Some("Dolby TrueHD + Dolby Atmos".into()),
                video_range_type: None,
                dv_profile: None,
            },
        ];

        let details = extract_stream_details(&streams).expect("stream details present");
        let v = details.video.expect("video present");
        assert_eq!(v.codec, "hevc");
        assert_eq!(v.width, 3840);
        assert_eq!(v.height, 2160);
        assert_eq!(v.hdr_type, "dolbyvision");

        let a = details.audio.expect("audio present");
        assert_eq!(a.codec, "truehd");
        assert_eq!(a.channels, 8);
    }

    use crate::config::Config;
    use crate::state::WidgetScope;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    struct MockJellyfin {
        base: String,
        paths: Arc<Mutex<Vec<String>>>,
    }

    impl MockJellyfin {
        fn paths(&self) -> Vec<String> {
            self.paths.lock().unwrap().clone()
        }

        fn saw(&self, needle: &str) -> bool {
            self.paths().iter().any(|p| p.contains(needle))
        }

        fn boxset_crawl_seen(&self) -> bool {
            self.paths()
                .iter()
                .any(|p| p.contains("IncludeItemTypes=BoxSet") && p.contains("Limit=200"))
        }
    }

    fn spawn_mock() -> MockJellyfin {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let server_paths = Arc::clone(&paths);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut socket) = stream else { break };
                let paths = Arc::clone(&server_paths);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    loop {
                        match socket.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let line = req.lines().next().unwrap_or("").to_string();
                    if let Some(path) = line.split_whitespace().nth(1) {
                        paths.lock().unwrap().push(path.to_string());
                    }
                    let body = mock_response(&line);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes());
                });
            }
        });
        MockJellyfin {
            base: format!("http://{addr}"),
            paths,
        }
    }

    fn mock_response(line: &str) -> String {
        if line.contains("/Persons") {
            return json!({"Items": [{"Id": "person1", "Name": "Actor", "Type": "Person"}]})
                .to_string();
        }
        if line.contains("/Shows/NextUp") {
            return json!({"Items": [next_episode()]}).to_string();
        }
        if line.contains("/UserItems/Resume") {
            if line.contains("IncludeItemTypes=Movie") {
                return json!({"Items": [movie_item("resume-movie")]}).to_string();
            }
            return json!({"Items": [progress_episode()]}).to_string();
        }
        if line.contains("/Items/Latest") {
            return json!([movie_item("latest-movie")]).to_string();
        }
        if line.contains("/Users/u1/Items") {
            if line.contains("IncludeItemTypes=BoxSet") && line.contains("Limit=200") {
                if line.contains("StartIndex=0") {
                    let items: Vec<_> = (0..200)
                        .map(|i| {
                            json!({"Id": format!("box{i}"), "Name": format!("Box {i}"), "Type": "BoxSet"})
                        })
                        .collect();
                    return json!({"Items": items}).to_string();
                }
                return json!({"Items": []}).to_string();
            }
            if line.contains("IncludeItemTypes=BoxSet") {
                return json!({"Items": [{"Id": "fav-box", "Name": "Fav Box", "Type": "BoxSet"}]})
                    .to_string();
            }
            if line.contains("IncludeItemTypes=Series") {
                return json!({"Items": [{"Id": "series-fav", "Name": "Show", "Type": "Series"}]})
                    .to_string();
            }
            return json!({"Items": [movie_item("list-movie")]}).to_string();
        }
        "{}".to_string()
    }

    fn movie_item(id: &str) -> serde_json::Value {
        json!({"Id": id, "Name": id, "Type": "Movie", "RunTimeTicks": 10_000_000_000i64,
               "UserData": {"PlaybackPositionTicks": 0, "Played": false}})
    }

    fn progress_episode() -> serde_json::Value {
        json!({"Id": "ep-progress", "Name": "Progress", "Type": "Episode",
               "SeriesId": "series-progress", "SeriesName": "Progress Show",
               "ParentIndexNumber": 1, "IndexNumber": 2,
               "RunTimeTicks": 20_000_000_000i64,
               "UserData": {"PlaybackPositionTicks": 1_000_000_000, "Played": false,
                            "LastPlayedDate": "2026-12-12T10:00:00Z"}})
    }

    fn next_episode() -> serde_json::Value {
        json!({"Id": "ep-next", "Name": "Next", "Type": "Episode",
               "SeriesId": "series-next", "SeriesName": "Next Show",
               "ParentIndexNumber": 2, "IndexNumber": 1,
               "RunTimeTicks": 20_000_000_000i64,
               "UserData": {"PlaybackPositionTicks": 0, "Played": false,
                            "LastPlayedDate": "2026-12-12T11:00:00Z"}})
    }

    fn client_and_state(mock: &MockJellyfin) -> (JellyfinClient, Arc<AppState>) {
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        (JellyfinClient::new(&cfg).unwrap(), AppState::new())
    }

    #[tokio::test]
    async fn userdata_scope_skips_boxset_crawl_and_people() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_widgets(&client, &state, WidgetScope::UserData)
            .await
            .unwrap();

        assert!(
            !mock.boxset_crawl_seen(),
            "library BoxSet crawl is Full-only"
        );
        assert!(!mock.saw("/Persons"), "people widget is library-derived");
        assert!(
            mock.paths()
                .iter()
                .any(|p| p.contains("IncludeItemTypes=BoxSet") && p.contains("Filters=IsFavorite")),
            "favorite collections still follow userdata"
        );
        let map = state.widgets.read().await;
        assert!(map.contains_key("continue_watching"));
        assert!(map.contains_key("next_up"));
        assert!(map.contains_key("favorite_collections"));
        assert!(!map.contains_key("collections"));
        assert!(!map.contains_key("cast"));
    }

    #[tokio::test]
    async fn full_scope_rebuilds_library_widgets() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_widgets(&client, &state, WidgetScope::Full)
            .await
            .unwrap();

        assert!(mock.boxset_crawl_seen());
        assert!(mock.saw("/Persons"));
        let map = state.widgets.read().await;
        assert_eq!(map["collections"].as_array().unwrap().len(), 200);
        assert_eq!(map["cast"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn full_scope_materializes_every_widget_name_and_alias() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_widgets(&client, &state, WidgetScope::Full)
            .await
            .unwrap();

        let map = state.widgets.read().await;
        for key in [
            "continue_watching",
            "in_progress_movies",
            "in_progress_episodes",
            "next_up",
            "recently_added_movies",
            "recently_added_episodes",
            "favorites_movies",
            "favorites_shows",
            "favorites_all",
            "collections",
            "favorite_collections",
            "recent_movies",
            "recent_episodes",
            "movies_in_progress",
            "tv_in_progress",
            "tv_next_up",
            "favorites",
            "resume",
            "random_movies",
            "random_tvshows",
            "random_all",
            "recent_all",
            "movie_recommendations",
            "unplayed_movies",
            "cast",
        ] {
            assert!(map.contains_key(key), "missing {key}");
        }
    }

    #[tokio::test]
    async fn userdata_scope_preserves_cached_library_widgets() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);
        {
            let mut map = state.widgets.write().await;
            map.insert(
                "collections".into(),
                json!([{"title": "cached-collection"}]),
            );
            map.insert("cast".into(), json!([{"title": "cached-cast"}]));
        }

        refresh_widgets(&client, &state, WidgetScope::UserData)
            .await
            .unwrap();

        let map = state.widgets.read().await;
        assert_eq!(map["collections"], json!([{"title": "cached-collection"}]));
        assert_eq!(map["cast"], json!([{"title": "cached-cast"}]));
    }

    #[tokio::test]
    async fn request_widget_refresh_queues_behind_a_running_leader() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);
        // Simulate another task already running a UserData refresh.
        assert_eq!(
            state.begin_widget_refresh(WidgetScope::UserData).await,
            Some(WidgetScope::UserData)
        );

        request_widget_refresh(&client, &state, WidgetScope::Full).await;

        assert!(
            mock.paths().is_empty(),
            "a queued request must not touch the network"
        );
        assert_eq!(state.next_widget_refresh().await, Some(WidgetScope::Full));
        assert_eq!(state.next_widget_refresh().await, None);
    }

    #[tokio::test]
    async fn full_scope_reuses_a_single_random_movie_query() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_widgets(&client, &state, WidgetScope::Full)
            .await
            .unwrap();

        let random_movie_calls = mock
            .paths()
            .iter()
            .filter(|p| p.contains("IncludeItemTypes=Movie") && p.contains("SortBy=Random"))
            .count();
        assert_eq!(random_movie_calls, 1, "random movie list is fetched once");
        let map = state.widgets.read().await;
        assert_eq!(map["random_movies"], map["movie_recommendations"]);
    }

    #[tokio::test]
    async fn fast_path_episode_stop_updates_only_stop_relevant_widgets() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);
        {
            let mut map = state.widgets.write().await;
            map.insert(
                "collections".into(),
                json!([{"title": "cached-collection"}]),
            );
            map.insert("cast".into(), json!([{"title": "cached-cast"}]));
        }

        refresh_stop_critical(&client, &state, Some("Episode"))
            .await
            .unwrap();

        assert!(mock.saw("/UserItems/Resume"));
        assert!(mock.saw("/Shows/NextUp"));
        assert!(
            mock.paths()
                .iter()
                .any(|p| p.contains("IncludeItemTypes=Episode")),
            "episode progress list is refreshed"
        );
        assert!(!mock.saw("IncludeItemTypes=BoxSet"));
        assert!(!mock.saw("/Persons"));

        let map = state.widgets.read().await;
        for key in [
            "continue_watching",
            "resume",
            "next_up",
            "tv_next_up",
            "in_progress_episodes",
            "tv_in_progress",
        ] {
            assert!(map.contains_key(key), "missing {key}");
        }
        assert!(!map.contains_key("in_progress_movies"));
        assert_eq!(map["collections"], json!([{"title": "cached-collection"}]));
        assert_eq!(map["cast"], json!([{"title": "cached-cast"}]));
        let eps = map["in_progress_episodes"].as_array().unwrap();
        assert_eq!(eps[0]["media_type"], "episode");
        // resume (series-progress) + nextup (series-next) are different series.
        assert_eq!(map["continue_watching"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn fast_path_movie_stop_updates_movie_progress_widgets() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_stop_critical(&client, &state, Some("Movie"))
            .await
            .unwrap();

        let map = state.widgets.read().await;
        assert!(map.contains_key("in_progress_movies"));
        assert!(map.contains_key("movies_in_progress"));
        assert!(!map.contains_key("in_progress_episodes"));
        assert!(map.contains_key("next_up"));
    }

    #[tokio::test]
    async fn fast_path_without_item_type_updates_generic_widgets_only() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_stop_critical(&client, &state, None).await.unwrap();

        let map = state.widgets.read().await;
        assert!(map.contains_key("continue_watching"));
        assert!(map.contains_key("next_up"));
        assert!(!map.contains_key("in_progress_episodes"));
        assert!(!map.contains_key("in_progress_movies"));
        assert!(!mock.paths().iter().any(|p| p.contains("IncludeItemTypes=")));
    }

    #[test]
    fn merge_continue_watching_dedupes_by_series_and_sorts_newest_first() {
        let client = JellyfinClient::new(&Config::default()).unwrap();
        let resume_item: JellyfinItem = serde_json::from_value(json!({
            "Id": "ep1", "Name": "One", "Type": "Episode", "SeriesId": "series-a",
            "UserData": {"LastPlayedDate": "2026-12-12T10:00:00Z",
                         "PlaybackPositionTicks": 1_000_000_000i64}
        }))
        .unwrap();
        let same_series_next: JellyfinItem = serde_json::from_value(json!({
            "Id": "ep2", "Name": "Two", "Type": "Episode", "SeriesId": "series-a",
            "UserData": {"LastPlayedDate": "2026-12-12T11:00:00Z"}
        }))
        .unwrap();
        let other_series: JellyfinItem = serde_json::from_value(json!({
            "Id": "ep3", "Name": "Three", "Type": "Episode", "SeriesId": "series-b",
            "UserData": {"LastPlayedDate": "2026-12-12T09:00:00Z"}
        }))
        .unwrap();

        let merged = merge_continue_watching(
            &client,
            vec![resume_item, other_series],
            vec![same_series_next],
        );

        assert_eq!(merged.len(), 2, "one entry per series");
        assert!(merged[0].plugin_url.contains("ep1"), "newest first");
        assert!(merged[1].plugin_url.contains("ep3"));
    }
}
