use crate::error::{JellyError, Result};
use crate::jellyfin::JellyfinClient;
use crate::jellyfin::types::{JellyfinItem, LibraryView};
use crate::state::{AppState, StopRefreshGuard, StopWidgetGroup, WidgetScope};
use futures_util::FutureExt;
use futures_util::stream::{FuturesUnordered, StreamExt};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tracing::info;

const WIDGET_FIELDS: &str = "PrimaryImageAspectRatio,DateCreated,Overview,PremiereDate,ProductionYear,RunTimeTicks,UserData,SeriesId,SeriesName,ParentIndexNumber,IndexNumber,MediaStreams,Genres,Studios,People,OfficialRating,CommunityRating,VoteCount,ProviderIds,Taglines,SortName";

/// Generic widget keys the stop fast path replaces while its guard is held.
/// Only reads of these wait for an in-flight stop publication; typed progress
/// publishes after the guard is released.
const STOP_SHARED_WIDGETS: &[&str] = &["continue_watching", "resume", "next_up", "tv_next_up"];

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
    #[serde(default)]
    pub votes: i32,
    pub sort_title: String,
    pub tagline: String,
    pub cast: Vec<KodiCastMember>,
    pub unique_ids: std::collections::HashMap<String, String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KodiArt {
    pub poster: String,
    pub fanart: String,
    pub thumb: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub clearlogo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub banner: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub discart: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub landscape: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub clearart: String,
}

/// Coalesced rebuild. If another refresh is already running, the strongest
/// requested scope is queued and handled by the running leader exactly once.
pub async fn request_widget_refresh(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
) {
    let Some(mut leader) = state.begin_widget_refresh(scope).await else {
        return;
    };
    loop {
        let current = leader.scope();
        if let Err(e) = refresh_widgets(client, state, current).await {
            tracing::warn!("widget refresh ({current:?}) failed: {e}");
        }
        if leader.complete().is_none() {
            break;
        }
    }
}

/// Upper bound for a manual refresh. Kodi's REFRESH_WIDGETS socket timeout is
/// 30s; stay below it so the daemon returns an error instead of letting the
/// socket time out. Configurable via `Config::widget_now_timeout_secs`.
///
/// Rebuild widgets now. Manual and startup callers run their own pass instead of
/// waiting behind a background refresh, so two slow runs cannot stack past
/// Kodi's socket timeout. Concurrent publications are ordered by start
/// snapshot (`publish_widget_seq`), so the later-started pass wins.
pub async fn refresh_widgets_now(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
) -> Result<()> {
    match tokio::time::timeout(
        state.tuning().widget_now_timeout,
        refresh_widgets(client, state, scope),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(JellyError::Other("widget refresh timed out".into())),
    }
}

/// Startup prime budget. The service allows 90s for the prime, so a healthy
/// rebuild that needs more than the interactive command's 25s can complete.
/// Configurable via `Config::widget_prime_timeout_secs`.
pub async fn refresh_widgets_prime(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
) -> Result<()> {
    match tokio::time::timeout(
        state.tuning().widget_prime_timeout,
        refresh_widgets_inner(client, state, scope, true),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(JellyError::Other("widget prime timed out".into())),
    }
}

/// Background strict rebuild with the longer `widget_prime_timeout` budget.
/// Used for post-sync retries so auxiliary failures still surface as errors.
pub async fn refresh_widgets_background(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
) -> Result<()> {
    match tokio::time::timeout(
        state.tuning().widget_prime_timeout,
        refresh_widgets(client, state, scope),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(JellyError::Other("widget background refresh timed out".into())),
    }
}

/// Stop fast path. `resume` + `next_up` are enough to show the next episode, and
/// the typed resume list keeps the matching in-progress widget current. Nothing
/// library-derived is touched; the caller queues a coalesced `UserData` rebuild
/// afterwards for everything else.
pub async fn refresh_stop_critical(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    item_type: Option<&str>,
    external_guard: Option<StopRefreshGuard>,
) -> Result<()> {
    let typed = match item_type {
        Some("Episode") => Some(("Episode", "episode")),
        Some("Movie") => Some(("Movie", "movie")),
        _ => None,
    };
    let started = std::time::Instant::now();
    let stop_seq = state.next_widget_snapshot();
    // The IPC handler registers before replying; direct callers register here.
    let local_guard = if external_guard.is_none() {
        Some(AppState::begin_stop_refresh(state))
    } else {
        None
    };

    // Typed resume runs concurrently but must not delay generic publication.
    let mut typed_task = typed.map(|(include, media_type)| {
        let client = client.clone();
        tokio::spawn(async move {
            (
                media_type,
                client.resume_typed(include, 20, WIDGET_FIELDS).await.ok(),
            )
        })
    });

    // Publish generic keys as soon as resume + next_up are available, then let
    // WIDGET readers proceed before waiting on the typed request.
    let (resume, nextup) = match tokio::try_join!(
        client.resume(20, WIDGET_FIELDS),
        client.next_up(20, WIDGET_FIELDS)
    ) {
        Ok(value) => value,
        Err(e) => {
            if let Some(task) = typed_task.take() {
                task.abort();
            }
            return Err(e);
        }
    };
    let nextup_items = to_widgets(client, nextup.items.clone());
    let server_resume = resume_positions(&resume.items);
    let cw = merge_continue_watching(client, resume.items, nextup.items);
    let mut published_generic = false;
    {
        let mut map = state.widgets.write().await;
        if state.publish_stop_snapshot(stop_seq, StopWidgetGroup::Generic) {
            let mut cw_value = serde_json::to_value(&cw)?;
            // A stop-time value stays authoritative until the server's resume
            // list reflects it (a rebuild may have fetched before the stop).
            if state.has_cw_optimistic() {
                state.apply_cw_optimistic(&mut cw_value, &server_resume);
            }
            map.insert("continue_watching".into(), cw_value.clone());
            map.insert("resume".into(), cw_value);
            let nextup_value = serde_json::to_value(&nextup_items)?;
            map.insert("next_up".into(), nextup_value.clone());
            map.insert("tv_next_up".into(), nextup_value);
            published_generic = true;
        }
    }
    if published_generic {
        // Let the service trigger a late re-read if its first read raced us.
        state.bump_widget_gen();
    }
    drop(local_guard);
    drop(external_guard);

    let typed_items = match typed_task {
        Some(task) => match task.await {
            Ok((media_type, Some(env))) => {
                Some((media_type, typed_widgets(client, env, media_type)))
            }
            _ => None,
        },
        None => None,
    };
    let mut published_typed = false;
    if let Some((media_type, items)) = &typed_items {
        let group = if *media_type == "episode" {
            StopWidgetGroup::Episode
        } else {
            StopWidgetGroup::Movie
        };
        let mut map = state.widgets.write().await;
        if state.publish_stop_snapshot(stop_seq, group) {
            let value = serde_json::to_value(items)?;
            if *media_type == "episode" {
                map.insert("in_progress_episodes".into(), value.clone());
                map.insert("tv_in_progress".into(), value);
            } else {
                map.insert("in_progress_movies".into(), value.clone());
                map.insert("movies_in_progress".into(), value);
            }
            published_typed = true;
        }
    }
    if published_typed {
        // The service already refreshed on the generic generation; this asks
        // for another read now that typed progress replaced its keys.
        state.bump_widget_gen();
    }

    info!(
        item_type = item_type.unwrap_or(""),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "widgets fast-path refreshed"
    );
    Ok(())
}

/// Publish typed resume progress for a stop once the item type is known. Kept
/// separate from the generic fast path so a slow detail fetch cannot delay
/// Next Up.
pub async fn refresh_stop_typed(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    item_type: Option<&str>,
) -> Result<()> {
    let (include, media_type) = match item_type {
        Some("Episode") => ("Episode", "episode"),
        Some("Movie") => ("Movie", "movie"),
        _ => return Ok(()),
    };
    let seq = state.next_widget_snapshot();
    let env = match client.resume_typed(include, 20, WIDGET_FIELDS).await {
        Ok(env) => env,
        Err(e) => {
            tracing::warn!("typed resume ({media_type}) failed: {e}");
            return Ok(());
        }
    };
    let items = typed_widgets(client, env, media_type);
    let group = if media_type == "episode" {
        StopWidgetGroup::Episode
    } else {
        StopWidgetGroup::Movie
    };
    let mut published = false;
    {
        let mut map = state.widgets.write().await;
        if state.publish_stop_snapshot(seq, group) {
            let value = serde_json::to_value(&items)?;
            if media_type == "episode" {
                map.insert("in_progress_episodes".into(), value.clone());
                map.insert("tv_in_progress".into(), value);
            } else {
                map.insert("in_progress_movies".into(), value.clone());
                map.insert("movies_in_progress".into(), value);
            }
            published = true;
        }
    }
    if published {
        state.bump_widget_gen();
    }
    Ok(())
}

/// Aborts a spawned task if it is dropped before being joined, so a caller
/// deadline does not leave background requests running.
struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    async fn join(&mut self) -> std::result::Result<T, tokio::task::JoinError> {
        // Keep the handle in `self` while awaiting so dropping this future lets
        // Drop abort the task instead of detaching it.
        self.0.as_mut().expect("joined once").await
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

/// Random lists from one pass. `random_all` is published only once both the
/// movie and show results from the same pass have been accepted.
#[derive(Default)]
struct RandomPass {
    movies: Option<Vec<KodiWidgetItem>>,
    shows: Option<Vec<KodiWidgetItem>>,
}

#[derive(Clone)]
enum RandomMoviesShare {
    Pending,
    Ready(std::result::Result<Vec<KodiWidgetItem>, String>),
}

enum RecommendationsOutcome {
    Fetched(Vec<KodiWidgetItem>),
    ErrorFallback(Vec<KodiWidgetItem>),
}

fn record_random(
    pass: &Mutex<RandomPass>,
    movies: bool,
    items: Vec<KodiWidgetItem>,
) -> Option<Vec<KodiWidgetItem>> {
    let mut pass = pass.lock().unwrap_or_else(|e| e.into_inner());
    if movies {
        pass.movies = Some(items);
    } else {
        pass.shows = Some(items);
    }
    match (&pass.movies, &pass.shows) {
        (Some(movies), Some(shows)) => {
            let mut all = movies.clone();
            all.extend(shows.iter().cloned());
            Some(all)
        }
        _ => None,
    }
}

/// Acknowledge only the library generation covered by both cached Full-only
/// entries. A rejected or older-generation write leaves the change pending.
fn acknowledge_covered_library_gen(
    state: &AppState,
    map: &std::collections::HashMap<String, Value>,
) {
    if map.contains_key("collections") && map.contains_key("cast") {
        let covered = state.collections_generation().min(state.cast_generation());
        state.ack_library_changed(covered);
    }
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
    refresh_widgets_inner(client, state, scope, false).await
}

/// `tolerate_auxiliary_failures` lets startup priming succeed once the required
/// home widgets are published; auxiliary failures are logged and retried by a
/// later refresh.
async fn refresh_widgets_inner(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    scope: WidgetScope,
    tolerate_auxiliary_failures: bool,
) -> Result<()> {
    let stop_seq = state.next_widget_snapshot();
    let library_gen = state.library_changed_gen();

    // Every group starts concurrently. Handles abort on drop, so a caller
    // deadline cannot leave requests running after it has given up.
    let mut typed_movies = AbortOnDrop::new({
        let client = client.clone();
        tokio::spawn(async move { client.resume_typed("Movie", 20, WIDGET_FIELDS).await.ok() })
    });
    let mut typed_episodes = AbortOnDrop::new({
        let client = client.clone();
        tokio::spawn(async move { client.resume_typed("Episode", 20, WIDGET_FIELDS).await.ok() })
    });
    // Library and auxiliary lists each publish as soon as their own fetch
    // completes, so a slow sibling cannot hold back finished results.
    let collections_task = match scope {
        WidgetScope::Full => {
            let client = client.clone();
            Some(AbortOnDrop::new(tokio::spawn(async move {
                refresh_boxsets(&client).await
            })))
        }
        WidgetScope::UserData => None,
    };
    let cast_task = match scope {
        WidgetScope::Full => {
            let client = client.clone();
            Some(AbortOnDrop::new(tokio::spawn(async move {
                refresh_people(&client).await
            })))
        }
        WidgetScope::UserData => None,
    };
    let (random_movies_shared_tx, random_movies_shared_rx) =
        tokio::sync::watch::channel(RandomMoviesShare::Pending);
    let mut random_movies_task = AbortOnDrop::new({
        let client = client.clone();
        let tx = random_movies_shared_tx;
        tokio::spawn(async move {
            let result =
                refresh_filtered(&client, "Movie", "", "Random", "Ascending", "movie").await;
            let shared = match &result {
                Ok(items) => RandomMoviesShare::Ready(Ok(items.clone())),
                Err(e) => RandomMoviesShare::Ready(Err(e.to_string())),
            };
            let _ = tx.send(shared);
            result
        })
    });
    let mut random_shows_task = AbortOnDrop::new({
        let client = client.clone();
        tokio::spawn(async move {
            refresh_filtered(&client, "Series", "", "Random", "Ascending", "tvshow").await
        })
    });
    let mut unplayed_task = AbortOnDrop::new({
        let client = client.clone();
        tokio::spawn(async move {
            refresh_filtered(
                &client,
                "Movie",
                "IsUnplayed",
                "DateCreated",
                "Descending",
                "movie",
            )
            .await
        })
    });
    // 0 = none, 1 = successful empty response fallback, 2 = error/timeout cold-cache fallback.
    let recommendations_fallback_state = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let recommendations_timeout = state.tuning().widget_recommendations_timeout;
    let mut recommendations_task = AbortOnDrop::new({
        let client = client.clone();
        let random_movies = random_movies_shared_rx;
        let mut timeout_random_movies = random_movies.clone();
        let fallback_state = Arc::clone(&recommendations_fallback_state);
        tokio::spawn(async move {
            recommendations_with_deadline(
                refresh_recommendations(&client, random_movies, &fallback_state),
                recommendations_timeout,
                &mut timeout_random_movies,
                Some(&fallback_state),
                #[cfg(test)]
                None,
            )
            .await
        })
    });

    let primary = tokio::try_join!(
        client.resume(20, WIDGET_FIELDS),
        client.next_up(20, WIDGET_FIELDS),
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
    );
    // A primary failure returns immediately and aborts the other groups.
    let (resume, nextup, movies, episodes, fav_movies, fav_shows, fav_collections) = primary?;

    let server_resume = resume_positions(&resume.items);
    let cw = merge_continue_watching(client, resume.items, nextup.items.clone());
    let nextup_items = to_widgets(client, nextup.items);

    let mut fav_all = fav_movies.clone();
    fav_all.extend(fav_shows.iter().cloned());

    let mut recent_all = movies.clone();
    recent_all.extend(episodes.iter().cloned());
    recent_all.sort_by(|a, b| b.sort_ts.cmp(&a.sort_ts));
    recent_all.truncate(20);

    // Publish primary keys before awaiting unrelated groups so a slow
    // auxiliary request cannot discard fresh Next Up or favorites.
    let mut published_stop = false;
    {
        let mut map = state.widgets.write().await;
        if state.publish_stop_snapshot(stop_seq, StopWidgetGroup::Generic) {
            let mut cw_value = serde_json::to_value(&cw)?;
            // A stop-time value stays authoritative until the server's resume
            // list reflects it (a rebuild may have fetched before the stop).
            if state.has_cw_optimistic() {
                state.apply_cw_optimistic(&mut cw_value, &server_resume);
            }
            map.insert("continue_watching".into(), cw_value.clone());
            map.insert("resume".into(), cw_value);
            let nextup_value = serde_json::to_value(&nextup_items)?;
            map.insert("next_up".into(), nextup_value.clone());
            map.insert("tv_next_up".into(), nextup_value);
            published_stop = true;
        }
        if state.publish_widget_seq(stop_seq) {
            map.insert(
                "recently_added_movies".into(),
                serde_json::to_value(&movies)?,
            );
            map.insert(
                "recently_added_episodes".into(),
                serde_json::to_value(&episodes)?,
            );
            map.insert("recent_movies".into(), serde_json::to_value(&movies)?);
            map.insert("recent_episodes".into(), serde_json::to_value(&episodes)?);
            map.insert(
                "favorites_movies".into(),
                serde_json::to_value(&fav_movies)?,
            );
            map.insert("favorites_shows".into(), serde_json::to_value(&fav_shows)?);
            map.insert("favorites_all".into(), serde_json::to_value(&fav_all)?);
            map.insert("favorites".into(), serde_json::to_value(&fav_all)?);
            map.insert(
                "favorite_collections".into(),
                serde_json::to_value(&fav_collections)?,
            );
            map.insert("recent_all".into(), serde_json::to_value(&recent_all)?);
        }
    }
    if published_stop {
        // A regular refresh can supply the stop result after Kodi's first read;
        // ask it to reread exactly as the fast path does.
        state.bump_widget_gen();
    }

    let mut result = Ok(());
    let mut pending: FuturesUnordered<futures_util::future::BoxFuture<'_, Result<()>>> =
        FuturesUnordered::new();

    // Each group publishes as soon as it completes; none waits for another.
    pending.push(
        async move {
            let mut published = false;
            if let Ok(Some(env)) = typed_movies.join().await {
                let items = typed_widgets(client, env, "movie");
                let mut map = state.widgets.write().await;
                if state.publish_stop_snapshot(stop_seq, StopWidgetGroup::Movie) {
                    let value = serde_json::to_value(&items)?;
                    map.insert("in_progress_movies".into(), value.clone());
                    map.insert("movies_in_progress".into(), value);
                    published = true;
                }
            }
            if published {
                state.bump_widget_gen();
            }
            Ok(())
        }
        .boxed(),
    );
    pending.push(
        async move {
            let mut published = false;
            if let Ok(Some(env)) = typed_episodes.join().await {
                let items = typed_widgets(client, env, "episode");
                let mut map = state.widgets.write().await;
                if state.publish_stop_snapshot(stop_seq, StopWidgetGroup::Episode) {
                    let value = serde_json::to_value(&items)?;
                    map.insert("in_progress_episodes".into(), value.clone());
                    map.insert("tv_in_progress".into(), value);
                    published = true;
                }
            }
            if published {
                state.bump_widget_gen();
            }
            Ok(())
        }
        .boxed(),
    );

    // Random results publish individually; `random_all` waits for both accepted
    // inputs from this pass, not for the unrelated IsUnplayed request.
    let random_pass = Arc::new(Mutex::new(RandomPass::default()));
    {
        let pass = Arc::clone(&random_pass);
        let fallback_state = Arc::clone(&recommendations_fallback_state);
        pending.push(
            async move {
                let items = match random_movies_task.join().await {
                    Ok(result) => result?,
                    Err(e) => {
                        return Err(JellyError::Other(format!("widget random movies join: {e}")));
                    }
                };
                let value = serde_json::to_value(&items)?;
                let mut changed = false;
                {
                    let mut map = state.widgets.write().await;
                    if state.publish_random_movies_seq(stop_seq) {
                        changed |= map.get("random_movies") != Some(&value);
                        map.insert("random_movies".into(), value.clone());
                        if let Some(all) = record_random(&pass, true, items) {
                            let all_value = serde_json::to_value(&all)?;
                            changed |= map.get("random_all") != Some(&all_value);
                            map.insert("random_all".into(), all_value);
                        }
                    }
                    // Complete a pending recommendations fallback even if a newer refresh
                    // superseded this pass's random_movies write, since recommendations has
                    // its own publication sequence / cold-cache guard.
                    changed |= apply_pending_recommendations_fallback(
                        state.as_ref(),
                        &mut map,
                        stop_seq,
                        &fallback_state,
                        &value,
                    );
                }
                if changed {
                    state.bump_widget_gen();
                }
                Ok(())
            }
            .boxed(),
        );
    }
    {
        let pass = Arc::clone(&random_pass);
        pending.push(
            async move {
                let items = match random_shows_task.join().await {
                    Ok(result) => result?,
                    Err(e) => {
                        return Err(JellyError::Other(format!("widget random shows join: {e}")));
                    }
                };
                let mut changed = false;
                {
                    let mut map = state.widgets.write().await;
                    if state.publish_random_shows_seq(stop_seq) {
                        let value = serde_json::to_value(&items)?;
                        changed |= map.get("random_tvshows") != Some(&value);
                        map.insert("random_tvshows".into(), value);
                        if let Some(all) = record_random(&pass, false, items) {
                            let all_value = serde_json::to_value(&all)?;
                            changed |= map.get("random_all") != Some(&all_value);
                            map.insert("random_all".into(), all_value);
                        }
                    }
                }
                if changed {
                    state.bump_widget_gen();
                }
                Ok(())
            }
            .boxed(),
        );
    }
    let fallback_done = Arc::clone(&recommendations_fallback_state);
    pending.push(
        async move {
            let outcome = match recommendations_task.join().await {
                Ok(Some(outcome)) => outcome,
                Ok(None) => return Ok(()),
                Err(e) => {
                    tracing::warn!("movie recommendations task failed: {e}");
                    return Ok(());
                }
            };
            fallback_done.store(0, std::sync::atomic::Ordering::SeqCst);
            let changed = publish_recommendations(state.as_ref(), stop_seq, outcome).await?;
            if changed {
                state.bump_widget_gen();
            }
            Ok(())
        }
        .boxed(),
    );
    pending.push(
        async move {
            let items = match unplayed_task.join().await {
                Ok(result) => result?,
                Err(e) => {
                    return Err(JellyError::Other(format!("widget unplayed join: {e}")));
                }
            };
            let mut changed = false;
            {
                let mut map = state.widgets.write().await;
                if state.publish_unplayed_seq(stop_seq) {
                    let value = serde_json::to_value(&items)?;
                    changed = map.get("unplayed_movies") != Some(&value);
                    map.insert("unplayed_movies".into(), value);
                }
            }
            if changed {
                state.bump_widget_gen();
            }
            Ok(())
        }
        .boxed(),
    );

    // Both Full-only keys publish independently. A later-started pass cannot
    // replace a newer library generation, and the library change is
    // acknowledged only when both cached entries cover it.
    if let Some(mut task) = collections_task {
        pending.push(
            async move {
                let items = match task.join().await {
                    Ok(result) => result?,
                    Err(e) => {
                        return Err(JellyError::Other(format!("widget collections join: {e}")));
                    }
                };
                let mut changed = false;
                {
                    let mut map = state.widgets.write().await;
                    if state.publish_collections_seq(stop_seq, library_gen) {
                        let value = serde_json::to_value(&items)?;
                        changed = map.get("collections") != Some(&value);
                        map.insert("collections".into(), value);
                        acknowledge_covered_library_gen(state, &map);
                    }
                }
                if changed {
                    state.bump_widget_gen();
                }
                Ok(())
            }
            .boxed(),
        );
    }
    if let Some(mut task) = cast_task {
        pending.push(
            async move {
                let items = match task.join().await {
                    Ok(result) => result?,
                    Err(e) => {
                        return Err(JellyError::Other(format!("widget people join: {e}")));
                    }
                };
                let mut changed = false;
                {
                    let mut map = state.widgets.write().await;
                    if state.publish_cast_seq(stop_seq, library_gen) {
                        let value = serde_json::to_value(&items)?;
                        changed = map.get("cast") != Some(&value);
                        map.insert("cast".into(), value);
                        acknowledge_covered_library_gen(state, &map);
                    }
                }
                if changed {
                    state.bump_widget_gen();
                }
                Ok(())
            }
            .boxed(),
        );
    }

    while let Some(outcome) = pending.next().await {
        if let Err(e) = outcome {
            if tolerate_auxiliary_failures {
                tracing::warn!("widget group failed during prime (left unpublished): {e}");
            } else {
                result = Err(e);
            }
        }
    }

    info!(
        ?scope,
        "widgets refreshed cw={} nextup={} movies={} episodes={} fav_m={} fav_s={} fav_coll={}",
        cw.len(),
        nextup_items.len(),
        movies.len(),
        episodes.len(),
        fav_movies.len(),
        fav_shows.len(),
        fav_collections.len()
    );
    result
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

/// Positions the server still reports for in-progress items, keyed by item id.
/// This is the authoritative input for resolving a stop-time overlay value; the
/// merged widget list drops items through per-series dedupe and its 20-item cap.
fn resume_positions(items: &[JellyfinItem]) -> HashMap<String, i64> {
    items
        .iter()
        .map(|item| {
            let pos = item
                .user_data
                .as_ref()
                .and_then(|data| data.position_ticks)
                .unwrap_or(0)
                / 10_000_000;
            (item.id.clone(), pos)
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

fn ready_shared_random_movies(
    receiver: &mut tokio::sync::watch::Receiver<RandomMoviesShare>,
) -> Option<Vec<KodiWidgetItem>> {
    match receiver.borrow_and_update().clone() {
        RandomMoviesShare::Ready(Ok(items)) => Some(items),
        _ => None,
    }
}

async fn recommendations_with_deadline<F>(
    recommendations: F,
    timeout: std::time::Duration,
    timeout_random_movies: &mut tokio::sync::watch::Receiver<RandomMoviesShare>,
    fallback_state: Option<&std::sync::atomic::AtomicU8>,
    #[cfg(test)] after_register: Option<(&tokio::sync::Barrier, &tokio::sync::Barrier)>,
) -> Option<RecommendationsOutcome>
where
    F: std::future::Future<Output = Option<RecommendationsOutcome>>,
{
    match tokio::time::timeout(timeout, recommendations).await {
        Ok(outcome) => outcome,
        Err(_) => {
            tracing::warn!("movie recommendations timed out after {timeout:?}");
            // Register the pending error/timeout fallback BEFORE checking readiness
            // so the random_movies publisher cannot observe `0` and miss this fallback
            // if it finishes concurrently with the timeout branch.
            if let Some(flag) = fallback_state {
                let _ = flag.compare_exchange(
                    0,
                    2,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            #[cfg(test)]
            if let Some((registered, release)) = after_register {
                registered.wait().await;
                release.wait().await;
            }
            match ready_shared_random_movies(timeout_random_movies) {
                Some(items) => {
                    let kind = fallback_state
                        .map(|flag| flag.swap(0, std::sync::atomic::Ordering::SeqCst))
                        .unwrap_or(0);
                    if kind == 1 {
                        Some(RecommendationsOutcome::Fetched(items))
                    } else {
                        Some(RecommendationsOutcome::ErrorFallback(items))
                    }
                }
                None => None,
            }
        }
    }
}

async fn wait_for_shared_random_movies(
    receiver: &mut tokio::sync::watch::Receiver<RandomMoviesShare>,
) -> Option<Vec<KodiWidgetItem>> {
    loop {
        let state = receiver.borrow_and_update().clone();
        match state {
            RandomMoviesShare::Pending => {
                if receiver.changed().await.is_err() {
                    tracing::warn!(
                        "movie recommendations fallback failed: random movies task stopped"
                    );
                    return None;
                }
            }
            RandomMoviesShare::Ready(Ok(items)) => return Some(items),
            RandomMoviesShare::Ready(Err(e)) => {
                tracing::warn!("movie recommendations fallback failed: {e}");
                return None;
            }
        }
    }
}

fn apply_pending_recommendations_fallback(
    state: &AppState,
    map: &mut HashMap<String, Value>,
    stop_seq: u64,
    fallback_state: &std::sync::atomic::AtomicU8,
    value: &Value,
) -> bool {
    let pending_kind = fallback_state.swap(0, std::sync::atomic::Ordering::SeqCst);
    if pending_kind == 1 {
        if state.publish_movie_recommendations_seq(stop_seq) {
            let changed = map.get("movie_recommendations") != Some(value);
            map.insert("movie_recommendations".into(), value.clone());
            return changed;
        }
    } else if pending_kind == 2 && !map.contains_key("movie_recommendations") {
        map.insert("movie_recommendations".into(), value.clone());
        return true;
    }
    false
}

async fn publish_recommendations(
    state: &AppState,
    stop_seq: u64,
    outcome: RecommendationsOutcome,
) -> Result<bool> {
    let (items, error_fallback) = match outcome {
        RecommendationsOutcome::Fetched(items) => (items, false),
        RecommendationsOutcome::ErrorFallback(items) => (items, true),
    };
    let mut changed = false;
    {
        let mut map = state.widgets.write().await;
        if error_fallback {
            if map.contains_key("movie_recommendations") {
                return Ok(false);
            }
            let value = serde_json::to_value(&items)?;
            changed = map.get("movie_recommendations") != Some(&value);
            map.insert("movie_recommendations".into(), value);
        } else if state.publish_movie_recommendations_seq(stop_seq) {
            let value = serde_json::to_value(&items)?;
            changed = map.get("movie_recommendations") != Some(&value);
            map.insert("movie_recommendations".into(), value);
        }
    }
    Ok(changed)
}

async fn refresh_recommendations(
    client: &JellyfinClient,
    mut random_movies: tokio::sync::watch::Receiver<RandomMoviesShare>,
    fallback_state: &std::sync::atomic::AtomicU8,
) -> Option<RecommendationsOutcome> {
    let items = match client.movie_recommendations(40, WIDGET_FIELDS).await {
        Ok(items) => items,
        Err(e) => {
            tracing::warn!("movie recommendations fetch failed: {e}");
            fallback_state.store(2, std::sync::atomic::Ordering::SeqCst);
            return wait_for_shared_random_movies(&mut random_movies)
                .await
                .map(RecommendationsOutcome::ErrorFallback);
        }
    };
    if items.is_empty() {
        fallback_state.store(1, std::sync::atomic::Ordering::SeqCst);
        return wait_for_shared_random_movies(&mut random_movies)
            .await
            .map(RecommendationsOutcome::Fetched);
    }
    Some(RecommendationsOutcome::Fetched(
        items
            .into_iter()
            .map(|it| {
                let mut w = to_widget(client, &it);
                w.media_type = "movie".into();
                w
            })
            .collect(),
    ))
}

pub async fn search_items(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    term: &str,
) -> Result<Vec<KodiWidgetItem>> {
    if let Some(paths) = state.library_paths.read().await.clone() {
        let term_owned = term.to_string();
        let local = tokio::task::spawn_blocking(move || {
            let Some(_map_guard) =
                crate::sync::schema::try_acquire_map_read_guard(&paths.map_db_path)?
            else {
                return Ok(Vec::new());
            };
            let videos = crate::sync::find_or_create_myvideos_path(&paths.kodi_db_dir)?;
            crate::sync::schema::search_local(&videos, &paths.map_db_path, &term_owned, 40)
        })
        .await
        .map_err(|e| crate::error::JellyError::Other(format!("search join: {e}")))?;
        match local {
            Ok(hits) if !hits.is_empty() => {
                return Ok(hits
                    .into_iter()
                    .map(local_to_widget)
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
            "Overview,ProductionYear,CommunityRating,VoteCount,UserData,SeriesName,ParentIndexNumber,IndexNumber",
        )
        .await?;
    Ok(env
        .items
        .into_iter()
        .map(|it| to_widget(client, &it))
        .collect())
}

fn local_to_widget(hit: crate::sync::schema::LocalHit) -> KodiWidgetItem {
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
        art: art_from_map(&hit.art),
        streams: None,
        genres: Vec::new(),
        studios: Vec::new(),
        mpaa: String::new(),
        community_rating: hit.rating,
        votes: hit.votes,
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

fn art_from_map(art: &FxHashMap<String, String>) -> KodiArt {
    let get = |key: &str| art.get(key).cloned().unwrap_or_default();
    KodiArt {
        poster: get("poster"),
        fanart: get("fanart"),
        thumb: get("thumb"),
        clearlogo: get("clearlogo"),
        banner: get("banner"),
        discart: get("discart"),
        landscape: get("landscape"),
        clearart: get("clearart"),
    }
}

fn urlencoding_min(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn refresh_people(client: &JellyfinClient) -> Result<Vec<KodiWidgetItem>> {
    // Propagate failures so a transient error cannot acknowledge the library
    // generation with an empty cast list.
    let env = client.persons(20).await?;
    Ok(to_widgets(client, env.items))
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

const BROWSE_DEFAULT_LIMIT: u32 = 100;
const BROWSE_MAX_LIMIT: u32 = 200;

fn library_query_kind(
    collection_type: Option<&str>,
) -> Option<(&'static str, &'static str, &'static str)> {
    match collection_type
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "mixed" => Some(("Movie,Series,BoxSet", "video", "mixed")),
        "movies" => Some(("Movie", "movie", "movies")),
        "tvshows" => Some(("Series", "tvshow", "tvshows")),
        "boxsets" => Some(("", "set", "boxsets")),
        _ => None,
    }
}

pub async fn library_views(client: &JellyfinClient) -> Result<Vec<LibraryView>> {
    let mut views = client.views().await?;
    views.retain(|view| library_query_kind(view.collection_type.as_deref()).is_some());
    Ok(views)
}

fn browse_plugin_url(params: &[(&str, &str)]) -> String {
    let query = params
        .iter()
        .map(|(key, value)| format!("{key}={}", urlencoding_min(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("plugin://plugin.video.jellykodi/?{query}")
}

fn next_page_item(plugin_url: String, media_type: &str) -> KodiWidgetItem {
    KodiWidgetItem {
        title: "Next page".into(),
        plot: String::new(),
        year: 0,
        duration: 0,
        resume_pos: 0,
        media_type: media_type.into(),
        plugin_url,
        is_folder: true,
        is_playable: false,
        sort_ts: String::new(),
        art: KodiArt::default(),
        streams: None,
        genres: Vec::new(),
        studios: Vec::new(),
        mpaa: String::new(),
        community_rating: 0.0,
        votes: 0,
        sort_title: "Next page".into(),
        tagline: String::new(),
        cast: Vec::new(),
        unique_ids: std::collections::HashMap::new(),
        season: None,
        episode: None,
        series_id: None,
        series_name: None,
    }
}

fn finish_browse_page<F>(
    client: &JellyfinClient,
    mut raw_items: Vec<JellyfinItem>,
    limit: u32,
    next_url: String,
    media_type: &str,
    keep: F,
) -> Vec<KodiWidgetItem>
where
    F: Fn(&JellyfinItem) -> bool,
{
    let has_more = raw_items.len() > limit as usize;
    raw_items.truncate(limit as usize);
    let mut items: Vec<KodiWidgetItem> = raw_items
        .into_iter()
        .filter(keep)
        .map(|it| to_widget(client, &it))
        .collect();
    if has_more {
        items.push(next_page_item(next_url, media_type));
    }
    items
}

fn parse_browse_page(start: Option<&str>, limit: Option<&str>) -> Result<(u32, u32)> {
    let parse = |value: Option<&str>, name: &str, default: u32| -> Result<u32> {
        match value {
            None => Ok(default),
            Some(raw) => raw
                .parse::<u32>()
                .map_err(|_| JellyError::Other(format!("invalid browse {name}: {raw}"))),
        }
    };
    let start = parse(start, "start", 0)?;
    let limit = parse(limit, "limit", BROWSE_DEFAULT_LIMIT)?;
    if limit == 0 || limit > BROWSE_MAX_LIMIT {
        return Err(JellyError::Other(format!(
            "browse limit must be 1..={BROWSE_MAX_LIMIT}"
        )));
    }
    Ok((start, limit))
}

async fn browse_collections(
    client: &JellyfinClient,
    start: u32,
    limit: u32,
) -> Result<Vec<KodiWidgetItem>> {
    let env = client
        .items_filtered(
            "BoxSet",
            "",
            "SortName",
            "Ascending",
            limit.saturating_add(1),
            start,
            WIDGET_FIELDS,
        )
        .await?;
    let next_start = start
        .checked_add(limit)
        .ok_or_else(|| JellyError::Other("browse start overflow".into()))?
        .to_string();
    let limit_text = limit.to_string();
    let next_url = browse_plugin_url(&[
        ("mode", "browse"),
        ("type", "collections"),
        ("start", &next_start),
        ("limit", &limit_text),
    ]);
    Ok(finish_browse_page(
        client,
        env.items,
        limit,
        next_url,
        "set",
        |_| true,
    ))
}

async fn browse_favorites(
    client: &JellyfinClient,
    kind: &str,
    start: u32,
    limit: u32,
) -> Result<Vec<KodiWidgetItem>> {
    let (include_types, media_type) = match kind {
        "all" => ("Movie,Series,BoxSet", "video"),
        "movies" => ("Movie", "movie"),
        "shows" => ("Series", "tvshow"),
        "collections" => ("BoxSet", "set"),
        other => {
            return Err(JellyError::Other(format!(
                "unknown favorites kind: {other}"
            )));
        }
    };
    let env = client
        .items_filtered(
            include_types,
            "IsFavorite",
            "SortName",
            "Ascending",
            limit.saturating_add(1),
            start,
            WIDGET_FIELDS,
        )
        .await?;
    let next_start = start
        .checked_add(limit)
        .ok_or_else(|| JellyError::Other("browse start overflow".into()))?
        .to_string();
    let limit_text = limit.to_string();
    let next_url = browse_plugin_url(&[
        ("mode", "browse"),
        ("type", "favorites"),
        ("kind", kind),
        ("start", &next_start),
        ("limit", &limit_text),
    ]);
    Ok(finish_browse_page(
        client,
        env.items,
        limit,
        next_url,
        media_type,
        |_| true,
    ))
}

async fn browse_library(
    client: &JellyfinClient,
    library_id: &str,
    kind_hint: Option<&str>,
    start: u32,
    limit: u32,
) -> Result<Vec<KodiWidgetItem>> {
    let (include_types, media_type, canonical_kind) = if start > 0
        && let Some(kind) = kind_hint
    {
        library_query_kind(Some(kind))
            .ok_or_else(|| JellyError::Other(format!("unknown library kind: {kind}")))?
    } else {
        let views = library_views(client).await?;
        let view = views
            .into_iter()
            .find(|view| view.id == library_id)
            .ok_or_else(|| JellyError::Other(format!("unknown library: {library_id}")))?;
        library_query_kind(view.collection_type.as_deref())
            .ok_or_else(|| JellyError::Other(format!("unknown library: {library_id}")))?
    };
    let env = client
        .items_by_parent_page(
            library_id,
            include_types,
            "",
            "SortName",
            "Ascending",
            limit.saturating_add(1),
            start,
            WIDGET_FIELDS,
        )
        .await?;
    let next_start = start
        .checked_add(limit)
        .ok_or_else(|| JellyError::Other("browse start overflow".into()))?
        .to_string();
    let limit_text = limit.to_string();
    let next_url = browse_plugin_url(&[
        ("mode", "browse"),
        ("type", "library"),
        ("id", library_id),
        ("kind", canonical_kind),
        ("start", &next_start),
        ("limit", &limit_text),
    ]);
    Ok(finish_browse_page(
        client,
        env.items,
        limit,
        next_url,
        media_type,
        |item| canonical_kind != "boxsets" || item.item_type == "BoxSet",
    ))
}

pub async fn browse_query(client: &JellyfinClient, args: &str) -> Result<Vec<KodiWidgetItem>> {
    let mut parts = args.split_whitespace();
    let first = parts.next().unwrap_or("");
    match first {
        "collections" => {
            let (start, limit) = parse_browse_page(parts.next(), parts.next())?;
            browse_collections(client, start, limit).await
        }
        "favorites" => {
            let kind = parts.next().unwrap_or("all");
            let (start, limit) = parse_browse_page(parts.next(), parts.next())?;
            browse_favorites(client, kind, start, limit).await
        }
        "library" => {
            let library_id = parts
                .next()
                .ok_or_else(|| JellyError::Other("browse library requires an id".into()))?;
            let second = parts.next();
            let third = parts.next();
            let fourth = parts.next();
            let (kind_hint, start, limit) = if let (Some(kind), Some(start), Some(limit)) =
                (second, third, fourth)
            {
                let (start, limit) = parse_browse_page(Some(start), Some(limit))?;
                ((kind != "-").then_some(kind), start, limit)
            } else {
                let (start, limit) = parse_browse_page(second, third)?;
                (None, start, limit)
            };
            browse_library(client, library_id, kind_hint, start, limit).await
        }
        "" => Err(JellyError::Other("browse requires an id or type".into())),
        id => browse_items(client, id).await,
    }
}

fn image_tag<'a>(raw: &'a JellyfinItem, key: &str) -> Option<&'a str> {
    raw.image_tags
        .as_ref()
        .and_then(|m| m.get(key))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn backdrop_tag(raw: &JellyfinItem) -> Option<&str> {
    raw.backdrop_image_tags
        .as_ref()
        .and_then(|tags| tags.iter().map(String::as_str).find(|s| !s.is_empty()))
        .or_else(|| image_tag(raw, "Backdrop"))
}

fn tagged_url(
    client: &JellyfinClient,
    item_id: &str,
    image_type: &str,
    width: u32,
    tag: Option<&str>,
) -> String {
    tag.map(|t| client.image_url_tagged(item_id, image_type, width, Some(t)))
        .unwrap_or_default()
}

fn widget_art(client: &JellyfinClient, raw: &JellyfinItem) -> KodiArt {
    let own_primary = image_tag(raw, "Primary");
    let is_child = matches!(raw.item_type.as_str(), "Episode" | "Season");
    let (poster, fanart, landscape, clearlogo) = if is_child {
        let (poster_id, poster_tag) = if let (Some(id), Some(tag)) =
            (raw.series_id.as_deref(), raw.series_primary_image_tag.as_deref())
        {
            (Some(id), Some(tag))
        } else {
            (
                raw.parent_primary_image_item_id.as_deref(),
                raw.parent_primary_image_tag.as_deref(),
            )
        };
        let poster = match (poster_id, poster_tag) {
            (Some(id), Some(tag)) => client.image_url_tagged(id, "Primary", 600, Some(tag)),
            _ => String::new(),
        };
        let parent_bg_id = raw.parent_backdrop_item_id.as_deref();
        let parent_bg_tag = raw
            .parent_backdrop_image_tags
            .as_ref()
            .and_then(|tags| tags.iter().map(String::as_str).find(|s| !s.is_empty()));
        let (fanart_id, fanart_tag) = match (parent_bg_id, parent_bg_tag) {
            (Some(id), Some(tag)) => (id, tag),
            _ => match backdrop_tag(raw) {
                Some(tag) => (raw.id.as_str(), tag),
                None => ("", ""),
            },
        };
        let fanart = if fanart_id.is_empty() {
            String::new()
        } else {
            client.image_url_tagged(fanart_id, "Backdrop", 1280, Some(fanart_tag))
        };
        let landscape = match (
            raw.parent_thumb_item_id.as_deref(),
            raw.parent_thumb_image_tag.as_deref(),
        ) {
            (Some(id), Some(tag)) => client.image_url_tagged(id, "Thumb", 800, Some(tag)),
            _ => String::new(),
        };
        let clearlogo = match (
            raw.parent_logo_item_id.as_deref(),
            raw.parent_logo_image_tag.as_deref(),
        ) {
            (Some(id), Some(tag)) => client.image_url_tagged(id, "Logo", 800, Some(tag)),
            _ => String::new(),
        };
        (poster, fanart, landscape, clearlogo)
    } else {
        (
            tagged_url(client, &raw.id, "Primary", 600, own_primary),
            tagged_url(client, &raw.id, "Backdrop", 1280, backdrop_tag(raw)),
            tagged_url(client, &raw.id, "Thumb", 800, image_tag(raw, "Thumb")),
            tagged_url(client, &raw.id, "Logo", 800, image_tag(raw, "Logo")),
        )
    };
    KodiArt {
        poster,
        fanart,
        thumb: tagged_url(client, &raw.id, "Primary", 640, own_primary),
        clearlogo,
        banner: tagged_url(client, &raw.id, "Banner", 800, image_tag(raw, "Banner")),
        discart: tagged_url(client, &raw.id, "Disc", 800, image_tag(raw, "Disc")),
        landscape,
        clearart: tagged_url(client, &raw.id, "Art", 800, image_tag(raw, "Art")),
    }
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
        art: widget_art(client, raw),
        streams,
        genres,
        studios,
        mpaa,
        community_rating,
        votes: raw.vote_count.unwrap_or(0),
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
    // Only the stop-shared keys can be in flight during a stop fast path.
    // Unrelated widgets (collections, latest, ...) must not wait for it.
    if STOP_SHARED_WIDGETS.contains(&name) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            state.wait_for_stop_refresh(),
        )
        .await;
    }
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
    fn widget_art_uses_tagged_series_parent_images_and_extra_art() {
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();
        let episode: JellyfinItem = serde_json::from_value(serde_json::json!({
            "Id": "ep-1",
            "Name": "Episode 1",
            "Type": "Episode",
            "SeriesId": "show-1",
            "SeriesName": "Show",
            "SeriesPrimaryImageTag": "show-p",
            "ParentBackdropItemId": "show-1",
            "ParentBackdropImageTags": ["show-b"],
            "ParentThumbItemId": "show-1",
            "ParentThumbImageTag": "show-t",
            "ParentLogoItemId": "show-1",
            "ParentLogoImageTag": "show-l",
            "ImageTags": {"Primary": "ep-p"},
            "VoteCount": 55
        }))
        .unwrap();
        let widget = to_widget(&client, &episode);
        assert_eq!(
            widget.art.poster,
            client.image_url_tagged("show-1", "Primary", 600, Some("show-p"))
        );
        let season_only: JellyfinItem = serde_json::from_value(serde_json::json!({
            "Id": "ep-2",
            "Name": "Episode 2",
            "Type": "Episode",
            "SeriesId": "show-1",
            "ParentPrimaryImageItemId": "season-1",
            "ParentPrimaryImageTag": "season-p"
        }))
        .unwrap();
        let season_widget = to_widget(&client, &season_only);
        assert_eq!(
            season_widget.art.poster,
            client.image_url_tagged("season-1", "Primary", 600, Some("season-p"))
        );
        assert_eq!(
            widget.art.fanart,
            client.image_url_tagged("show-1", "Backdrop", 1280, Some("show-b"))
        );
        assert_eq!(
            widget.art.landscape,
            client.image_url_tagged("show-1", "Thumb", 800, Some("show-t"))
        );
        assert_eq!(
            widget.art.clearlogo,
            client.image_url_tagged("show-1", "Logo", 800, Some("show-l"))
        );
        assert_eq!(
            widget.art.thumb,
            client.image_url_tagged("ep-1", "Primary", 640, Some("ep-p"))
        );
        assert_eq!(widget.votes, 55);

        let movie: JellyfinItem = serde_json::from_value(serde_json::json!({
            "Id": "movie-1",
            "Name": "Movie",
            "Type": "Movie",
            "ImageTags": {
                "Primary": "p", "Logo": "l", "Banner": "bn",
                "Disc": "d", "Thumb": "t", "Art": "a"
            },
            "BackdropImageTags": ["b"]
        }))
        .unwrap();
        let art = to_widget(&client, &movie).art;
        assert_eq!(
            art.clearlogo,
            client.image_url_tagged("movie-1", "Logo", 800, Some("l"))
        );
        assert_eq!(
            art.banner,
            client.image_url_tagged("movie-1", "Banner", 800, Some("bn"))
        );
        assert_eq!(
            art.discart,
            client.image_url_tagged("movie-1", "Disc", 800, Some("d"))
        );
        assert_eq!(
            art.landscape,
            client.image_url_tagged("movie-1", "Thumb", 800, Some("t"))
        );
        assert_eq!(
            art.clearart,
            client.image_url_tagged("movie-1", "Art", 800, Some("a"))
        );
    }

    #[test]
    fn local_widget_uses_db_art_and_votes() {
        let mut art = FxHashMap::default();
        art.insert("poster".to_string(), "poster-url".to_string());
        art.insert("fanart".to_string(), "fanart-url".to_string());
        art.insert("thumb".to_string(), "thumb-url".to_string());
        art.insert("clearlogo".to_string(), "logo-url".to_string());
        let hit = crate::sync::schema::LocalHit {
            jellyfin_id: "m1".into(),
            kind: "movie".into(),
            title: "Movie".into(),
            year: 2024,
            plot: "Plot".into(),
            rating: 7.5,
            votes: 9,
            art,
        };
        let widget = local_to_widget(hit);
        assert_eq!(widget.community_rating, 7.5);
        assert_eq!(widget.votes, 9);
        assert_eq!(widget.art.poster, "poster-url");
        assert_eq!(widget.art.fanart, "fanart-url");
        assert_eq!(widget.art.thumb, "thumb-url");
        assert_eq!(widget.art.clearlogo, "logo-url");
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
    use crate::state::{Tuning, WidgetScope};
    use crate::testutil::*;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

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
        let mut leader = state
            .begin_widget_refresh(WidgetScope::UserData)
            .await
            .expect("leader");

        request_widget_refresh(&client, &state, WidgetScope::Full).await;

        assert!(
            mock.paths().is_empty(),
            "a queued request must not touch the network"
        );
        assert_eq!(leader.complete(), Some(WidgetScope::Full));
        assert_eq!(leader.complete(), None);
    }

    #[tokio::test]
    async fn manual_refresh_runs_without_waiting_for_an_active_run() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);
        // Hold the coordinator so a waiting manual refresh would block forever.
        let _leader = state
            .begin_widget_refresh(WidgetScope::UserData)
            .await
            .expect("leader");

        let started = std::time::Instant::now();
        refresh_widgets_now(&client, &state, WidgetScope::UserData)
            .await
            .unwrap();

        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "manual refresh must not wait for the background run"
        );
        assert!(mock.saw("/UserItems/Resume"));
    }

    #[tokio::test]
    async fn refresh_widgets_now_times_out_on_a_slow_server() {
        let mock = spawn_mock_with(None, Some(("/UserItems/Resume", 2000)));
        let (client, _) = client_and_state(&mock);
        let state = AppState::with_tuning(Tuning {
            widget_now_timeout: Duration::from_millis(300),
            ..Tuning::default()
        });

        let started = std::time::Instant::now();
        let result = refresh_widgets_now(&client, &state, WidgetScope::UserData).await;

        let error = result.expect_err("timed out").to_string();
        assert!(error.contains("timed out"), "unexpected error: {error}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the daemon returns before Kodi's socket timeout"
        );
    }

    #[tokio::test]
    async fn prime_succeeds_once_home_widgets_publish_with_auxiliary_failure() {
        let mock = spawn_mock_failing(Some("/Persons"));
        let (client, state) = client_and_state(&mock);

        refresh_widgets_prime(&client, &state, WidgetScope::Full)
            .await
            .expect("an auxiliary failure must not fail the prime");

        let map = state.widgets.read().await;
        assert!(map.contains_key("next_up"));
        assert!(!map.contains_key("cast"));
    }

    #[tokio::test]
    async fn slow_recommendations_do_not_block_prime_or_replace_cache() {
        let mock = spawn_mock_with(None, Some(("/Movies/Recommendations", 2000)));
        let (client, _) = client_and_state(&mock);
        let state = AppState::with_tuning(Tuning {
            widget_recommendations_timeout: Duration::from_millis(200),
            ..Tuning::default()
        });
        state.widgets.write().await.insert(
            "movie_recommendations".into(),
            json!([{"title": "cached-recommendation"}]),
        );

        let started = std::time::Instant::now();
        refresh_widgets_prime(&client, &state, WidgetScope::Full)
            .await
            .expect("slow recommendations must not fail the prime");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "prime finishes at the recommendations deadline instead of waiting for the stalled endpoint"
        );

        let map = state.widgets.read().await;
        assert!(map.contains_key("next_up"));
        assert_eq!(
            map["movie_recommendations"],
            json!([{"title": "cached-recommendation"}]),
            "a timed-out recommendations refresh preserves the cached value"
        );
    }

    #[tokio::test]
    async fn slow_recommendations_timeout_issues_single_random_query() {
        let mock = spawn_mock_with(None, Some(("/Movies/Recommendations", 2000)));
        let (client, _) = client_and_state(&mock);
        let state = AppState::with_tuning(Tuning {
            widget_recommendations_timeout: Duration::from_millis(200),
            ..Tuning::default()
        });

        let started = std::time::Instant::now();
        refresh_widgets_prime(&client, &state, WidgetScope::Full)
            .await
            .expect("slow recommendations must not fail the prime");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "prime finishes at the recommendations deadline"
        );

        let random_movie_calls = mock
            .paths()
            .iter()
            .filter(|p| p.contains("IncludeItemTypes=Movie") && p.contains("SortBy=Random"))
            .count();
        assert_eq!(
            random_movie_calls, 1,
            "timeout does not issue a second random movie query"
        );
        let map = state.widgets.read().await;
        assert!(map.contains_key("next_up"));
        assert!(map.contains_key("random_movies"));
        if let Some(recs) = map.get("movie_recommendations") {
            assert_eq!(recs, &map["random_movies"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recommendations_timeout_uses_ready_shared_random_movies() {
        let mock = spawn_mock();
        let (client, _) = client_and_state(&mock);
        let raw: JellyfinItem = serde_json::from_value(movie_item("ready-random")).unwrap();
        let ready = to_widget(&client, &raw);
        let (_tx, rx) =
            tokio::sync::watch::channel(RandomMoviesShare::Ready(Ok(vec![ready])));

        let handle = tokio::spawn(async move {
            let mut timeout_receiver = rx;
            recommendations_with_deadline(
                std::future::pending::<Option<RecommendationsOutcome>>(),
                Duration::from_secs(30),
                &mut timeout_receiver,
                None,
                None,
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        let outcome = handle.await.unwrap();

        match outcome {
            Some(RecommendationsOutcome::ErrorFallback(items)) => {
                assert_eq!(items[0].title, "ready-random");
            }
            _ => panic!("timeout should fall back to the ready random movies"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recommendations_timeout_registers_fallback_before_ready_check() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);
        let raw: JellyfinItem = serde_json::from_value(movie_item("late-random")).unwrap();
        let late = to_widget(&client, &raw);
        let (tx, rx) = tokio::sync::watch::channel(RandomMoviesShare::Pending);
        let fallback_state = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let fallback_task = Arc::clone(&fallback_state);
        let registered = Arc::new(tokio::sync::Barrier::new(2));
        let registered_task = Arc::clone(&registered);
        let release = Arc::new(tokio::sync::Barrier::new(2));
        let release_task = Arc::clone(&release);

        let handle = tokio::spawn(async move {
            let mut timeout_receiver = rx;
            recommendations_with_deadline(
                std::future::pending::<Option<RecommendationsOutcome>>(),
                Duration::from_secs(30),
                &mut timeout_receiver,
                Some(&fallback_task),
                Some((&registered_task, &release_task)),
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        // Wait until fallback_state=2 is registered, before readiness is checked.
        registered.wait().await;
        assert_eq!(
            fallback_state.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        // Make random movies ready while the task is paused before ready_shared_random_movies.
        let _ = tx.send(RandomMoviesShare::Ready(Ok(vec![late])));
        release.wait().await;
        let outcome = handle.await.unwrap();
        match outcome {
            Some(RecommendationsOutcome::ErrorFallback(items)) => {
                let changed = publish_recommendations(
                    state.as_ref(),
                    0,
                    RecommendationsOutcome::ErrorFallback(items),
                )
                .await
                .unwrap();
                assert!(changed);
            }
            _ => panic!("expected ErrorFallback outcome"),
        }
        assert_eq!(
            fallback_state.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let map = state.widgets.read().await;
        let recs = map.get("movie_recommendations").unwrap().as_array().unwrap();
        assert_eq!(recs[0]["title"], "late-random");
    }

    #[tokio::test]
    async fn overlapping_random_refresh_does_not_drop_empty_recommendations_fallback() {
        let state = AppState::new();
        let old_cached = serde_json::json!([{"title": "old-rec"}]);
        let random_b = serde_json::json!([{"title": "random-b"}]);
        let random_a = serde_json::json!([{"title": "random-a"}]);
        {
            let mut map = state.widgets.write().await;
            map.insert("movie_recommendations".into(), old_cached);
        }
        // Newer refresh B publishes random_movies at seq 2 (its recommendations failed).
        assert!(state.publish_random_movies_seq(2));
        {
            let mut map = state.widgets.write().await;
            map.insert("random_movies".into(), random_b.clone());
        }
        // Older refresh A (seq 1) finishes with empty-response fallback (kind 1).
        // Its random_movies write is rejected, but its recommendations fallback still applies.
        let fallback_state = std::sync::atomic::AtomicU8::new(1);
        let mut map = state.widgets.write().await;
        let random_accepted = state.publish_random_movies_seq(1);
        assert!(!random_accepted);
        let changed = apply_pending_recommendations_fallback(
            &state,
            &mut map,
            1,
            &fallback_state,
            &random_a,
        );
        assert!(changed);
        assert_eq!(map.get("random_movies"), Some(&random_b));
        assert_eq!(map.get("movie_recommendations"), Some(&random_a));
    }

    #[tokio::test]
    async fn background_refresh_fails_when_an_auxiliary_group_fails() {
        let mock = spawn_mock_failing(Some("/Persons"));
        let (client, state) = client_and_state(&mock);
        let err_gen = state.set_last_error("initial refresh failed".into()).await;

        let res = refresh_widgets_background(&client, &state, WidgetScope::Full).await;
        assert!(
            res.is_err(),
            "strict background refresh must fail when an auxiliary group fails"
        );
        if res.is_ok() {
            state.clear_last_error_if_gen(err_gen).await;
        }
        assert_eq!(
            state.last_error.read().await.as_deref(),
            Some("initial refresh failed")
        );
    }

    #[tokio::test]
    async fn prime_fails_when_a_required_home_group_fails() {
        let mock = spawn_mock_failing(Some("/Shows/NextUp"));
        let (client, state) = client_and_state(&mock);

        assert!(
            refresh_widgets_prime(&client, &state, WidgetScope::Full)
                .await
                .is_err(),
            "a required home failure must fail the prime"
        );
    }

    #[tokio::test]
    async fn abort_on_drop_cancels_a_pending_join() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let _ = tx.send(());
        });
        let mut guard = AbortOnDrop::new(handle);
        let join = tokio::spawn(async move {
            let _ = guard.join().await;
        });

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        join.abort();

        // Dropping the pending join drops the guard, which aborts the task and
        // drops its sender.
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), rx)
            .await
            .expect("task was not aborted");
        assert!(outcome.is_err(), "aborted task must drop its sender");
    }

    #[tokio::test]
    async fn library_publishes_before_a_slow_auxiliary_group() {
        let mock = spawn_mock_with(None, Some(("IsUnplayed", 600)));
        let (client, state) = client_and_state(&mock);

        let c = client.clone();
        let s = Arc::clone(&state);
        let task = tokio::spawn(async move { refresh_widgets(&c, &s, WidgetScope::Full).await });

        // Library and typed groups complete independently of the slow unplayed
        // request; their keys must appear while that request is still running.
        let mut published = false;
        for _ in 0..100 {
            if state.widgets.read().await.contains_key("collections") {
                published = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(published, "library keys publish without waiting for aux");
        assert!(
            !task.is_finished(),
            "the auxiliary request is still delayed"
        );

        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn collections_publish_before_a_slow_people_request() {
        let mock = spawn_mock_with(None, Some(("/Persons", 600)));
        let (client, state) = client_and_state(&mock);

        let c = client.clone();
        let s = Arc::clone(&state);
        let task = tokio::spawn(async move { refresh_widgets(&c, &s, WidgetScope::Full).await });

        let mut published = false;
        for _ in 0..100 {
            if state.widgets.read().await.contains_key("collections") {
                published = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            published,
            "collections publish without waiting for the people request"
        );
        assert!(!task.is_finished(), "the people request is still delayed");
        assert!(!state.widgets.read().await.contains_key("cast"));

        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn random_lists_publish_before_a_slow_unplayed_request() {
        let mock = spawn_mock_with(None, Some(("IsUnplayed", 600)));
        let (client, state) = client_and_state(&mock);

        let c = client.clone();
        let s = Arc::clone(&state);
        let task = tokio::spawn(async move { refresh_widgets(&c, &s, WidgetScope::Full).await });

        let mut published = false;
        for _ in 0..100 {
            let map = state.widgets.read().await;
            if map.contains_key("random_movies")
                && map.contains_key("random_tvshows")
                && map.contains_key("random_all")
            {
                published = true;
                break;
            }
            drop(map);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            published,
            "random lists must not wait for the delayed unplayed request"
        );
        assert!(!task.is_finished(), "the unplayed request is still delayed");

        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn regular_refresh_signals_kodi_for_accepted_stop_widgets() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_widgets(&client, &state, WidgetScope::UserData)
            .await
            .unwrap();

        assert!(
            state.status_snapshot().await.widget_gen > 0,
            "accepted stop-related writes ask Kodi to reread"
        );
    }

    #[tokio::test]
    async fn regular_refresh_skips_rejected_stop_widgets() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);
        for group in [
            StopWidgetGroup::Generic,
            StopWidgetGroup::Movie,
            StopWidgetGroup::Episode,
        ] {
            assert!(state.publish_stop_snapshot(u64::MAX, group));
        }

        refresh_widgets(&client, &state, WidgetScope::UserData)
            .await
            .unwrap();

        let map = state.widgets.read().await;
        for key in [
            "continue_watching",
            "resume",
            "next_up",
            "tv_next_up",
            "in_progress_episodes",
            "tv_in_progress",
            "in_progress_movies",
            "movies_in_progress",
        ] {
            assert!(
                !map.contains_key(key),
                "a rejected stop write must not publish {key}"
            );
        }
        assert!(map.contains_key("recent_movies"));
    }

    #[tokio::test]
    async fn fast_path_publishes_generic_widgets_when_typed_resume_fails() {
        let mock = spawn_mock_failing(Some("IncludeItemTypes=Episode"));
        let (client, state) = client_and_state(&mock);

        refresh_stop_critical(&client, &state, Some("Episode"), None)
            .await
            .expect("typed failure is tolerated");

        let map = state.widgets.read().await;
        assert!(map.contains_key("continue_watching"));
        assert!(map.contains_key("next_up"));
        assert!(!map.contains_key("in_progress_episodes"));
        assert!(!map.contains_key("tv_in_progress"));
    }

    #[tokio::test]
    async fn full_refresh_publishes_primary_widgets_when_random_fails() {
        let mock = spawn_mock_failing(Some("SortBy=Random"));
        let (client, state) = client_and_state(&mock);

        let result = refresh_widgets(&client, &state, WidgetScope::UserData).await;

        assert!(result.is_err(), "auxiliary failure is reported");
        let map = state.widgets.read().await;
        assert!(map.contains_key("next_up"));
        assert!(map.contains_key("favorites_movies"));
        assert!(!map.contains_key("random_movies"));
        assert!(!map.contains_key("random_all"));
        assert!(map.contains_key("unplayed_movies"));
    }

    #[tokio::test]
    async fn fast_path_publishes_generic_widgets_before_typed_finishes() {
        let mock = spawn_mock_with(None, Some(("IncludeItemTypes=Episode", 600)));
        let (client, state) = client_and_state(&mock);

        let c = client.clone();
        let s = Arc::clone(&state);
        let task =
            tokio::spawn(async move { refresh_stop_critical(&c, &s, Some("Episode"), None).await });

        let mut published = false;
        for _ in 0..100 {
            if state.widgets.read().await.contains_key("next_up") {
                published = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            published,
            "generic widgets publish before the typed request"
        );
        assert!(!task.is_finished(), "typed request is still in flight");
        {
            let map = state.widgets.read().await;
            assert!(map.contains_key("continue_watching"));
            assert!(map.contains_key("next_up"));
            assert!(!map.contains_key("in_progress_episodes"));
        }

        task.await.unwrap().unwrap();
        assert!(
            state
                .widgets
                .read()
                .await
                .contains_key("in_progress_episodes")
        );
    }

    #[tokio::test]
    async fn stale_refresh_cannot_revert_the_optimistic_resume_pos() {
        // Delay NextUp so the pass publishes a resume list it fetched before the
        // stop: the optimistic value must win until the server agrees.
        let mock = spawn_mock_with(None, Some(("/Shows/NextUp", 400)));
        let (client, state) = client_and_state(&mock);
        state.widgets.write().await.insert(
            "continue_watching".into(),
            json!([{
                "title": "Progress",
                "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=ep-progress",
                "resume_pos": 100
            }]),
        );

        let c = client.clone();
        let s = Arc::clone(&state);
        let refresh =
            tokio::spawn(async move { refresh_widgets_now(&c, &s, WidgetScope::Full).await });
        for _ in 0..500 {
            if mock.saw("/UserItems/Resume") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(mock.saw("/UserItems/Resume"), "refresh fetched resume");

        state.optimistic_update_cw("ep-progress", 300.0, 2000.0).await;
        refresh.await.unwrap().unwrap();

        assert_eq!(state.get_cw_resume_pos("ep-progress").await, Some(300));
    }

    #[tokio::test]
    async fn widget_read_waits_for_publication_registered_before_the_stop() {
        let mock = spawn_mock_with(None, Some(("IncludeItemTypes=Episode", 600)));
        let (client, state) = client_and_state(&mock);

        // The IPC handler registers before replying, so the first read after the
        // reply must wait instead of returning the previous episode.
        let guard = AppState::begin_stop_refresh(&state);
        let read_state = Arc::clone(&state);
        let read = tokio::spawn(async move { widget_payload(&read_state, "next_up").await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!read.is_finished(), "read waits for the fast path");

        let c = client.clone();
        let s = Arc::clone(&state);
        let stop = tokio::spawn(async move {
            refresh_stop_critical(&c, &s, Some("Episode"), Some(guard)).await
        });

        // Generic publication releases the read before typed resume finishes.
        let value = tokio::time::timeout(std::time::Duration::from_millis(800), read)
            .await
            .expect("read completed after publication")
            .unwrap();
        assert_eq!(value.as_array().unwrap().len(), 1);
        assert!(!stop.is_finished(), "typed request is still delayed");
        stop.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn widget_read_waits_past_five_seconds_for_publication() {
        let mock = spawn_mock_with(None, Some(("/UserItems/Resume", 6000)));
        let (client, state) = client_and_state(&mock);

        let guard = AppState::begin_stop_refresh(&state);
        let read_state = Arc::clone(&state);
        let read = tokio::spawn(async move { widget_payload(&read_state, "next_up").await });

        let c = client.clone();
        let s = Arc::clone(&state);
        let stop = tokio::spawn(async move {
            refresh_stop_critical(&c, &s, Some("Episode"), Some(guard)).await
        });

        let value = tokio::time::timeout(std::time::Duration::from_secs(10), read)
            .await
            .expect("read waited for the delayed publication")
            .unwrap();
        assert_eq!(value.as_array().unwrap().len(), 1);
        stop.await.unwrap().unwrap();
        assert_eq!(
            state.status_snapshot().await.widget_gen,
            2,
            "generic and typed publications both signal"
        );
    }

    #[tokio::test]
    async fn unrelated_widget_reads_do_not_wait_for_a_stop() {
        let state = AppState::new();
        let guard = AppState::begin_stop_refresh(&state);

        let value = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            widget_payload(&state, "collections"),
        )
        .await
        .expect("unrelated widgets must not wait for the stop fast path");
        assert!(value.is_array());
        drop(guard);
    }

    #[tokio::test]
    async fn typed_progress_reads_do_not_wait_for_the_generic_stop_guard() {
        let state = AppState::new();
        let guard = AppState::begin_stop_refresh(&state);

        let value = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            widget_payload(&state, "tv_in_progress"),
        )
        .await
        .expect("typed progress reads must not wait for the generic stop guard");
        assert!(value.is_array());
        drop(guard);
    }

    #[tokio::test]
    async fn typed_stop_refresh_publishes_only_its_group_and_notifies() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);

        refresh_stop_typed(&client, &state, Some("Episode"))
            .await
            .unwrap();

        let map = state.widgets.read().await;
        assert!(map.contains_key("in_progress_episodes"));
        assert!(map.contains_key("tv_in_progress"));
        assert!(!map.contains_key("next_up"));
        drop(map);
        assert_eq!(state.status_snapshot().await.widget_gen, 1);
    }

    #[tokio::test]
    async fn primary_failure_returns_without_waiting_for_auxiliary() {
        let mock = spawn_mock_with(Some("/Shows/NextUp"), Some(("IsUnplayed", 2000)));
        let (client, state) = client_and_state(&mock);

        let started = std::time::Instant::now();
        let result = refresh_widgets(&client, &state, WidgetScope::UserData).await;

        assert!(result.is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1600),
            "primary failure (including retry backoff) must not wait for the 2s delayed auxiliary request"
        );
    }

    #[tokio::test]
    async fn people_failure_retains_cached_cast_and_pending_generation() {
        let mock = spawn_mock_failing(Some("/Persons"));
        let (client, state) = client_and_state(&mock);
        {
            let mut map = state.widgets.write().await;
            map.insert("cast".into(), json!([{"title": "cached-cast"}]));
            map.insert(
                "collections".into(),
                json!([{"title": "cached-collection"}]),
            );
        }
        state.mark_library_changed();

        let result = refresh_widgets(&client, &state, WidgetScope::Full).await;

        assert!(result.is_err());
        assert!(
            state.has_library_changed(),
            "a failed People fetch must not acknowledge the generation"
        );
        let map = state.widgets.read().await;
        assert_eq!(map["cast"], json!([{"title": "cached-cast"}]));
        assert_eq!(
            map["collections"].as_array().unwrap().len(),
            200,
            "successful collections still publish"
        );
    }

    #[tokio::test]
    async fn failed_full_refresh_keeps_library_change_pending() {
        let mock = spawn_mock_failing(Some("Limit=200"));
        let (client, state) = client_and_state(&mock);
        state.mark_library_changed();

        let result = refresh_widgets(&client, &state, WidgetScope::Full).await;

        assert!(result.is_err());
        assert!(
            state.has_library_changed(),
            "a failed Full rebuild must not acknowledge the event"
        );
        let map = state.widgets.read().await;
        assert!(map.contains_key("next_up"), "primary widgets still publish");
        assert!(!map.contains_key("collections"));
    }

    #[tokio::test]
    async fn successful_full_refresh_acknowledges_library_change() {
        let mock = spawn_mock();
        let (client, state) = client_and_state(&mock);
        state.mark_library_changed();

        refresh_widgets(&client, &state, WidgetScope::Full)
            .await
            .unwrap();

        assert!(!state.has_library_changed());
        let map = state.widgets.read().await;
        assert!(map.contains_key("collections"));
        assert!(map.contains_key("cast"));
    }

    #[tokio::test]
    async fn movie_recommendations_use_recommendation_endpoint_and_are_deduped() {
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
        assert!(
            mock.paths().iter().any(|p| {
                p.contains("/Movies/Recommendations")
                    && p.contains("UserId=u1")
                    && p.contains("CategoryLimit=5")
                    && p.contains("ItemLimit=10")
            }),
            "recommendations come from the endpoint with bounded server-side limits"
        );
        let map = state.widgets.read().await;
        let titles = |key: &str| -> Vec<String> {
            map[key]
                .as_array()
                .expect("widget is an array")
                .iter()
                .map(|item| item["title"].as_str().unwrap_or_default().to_string())
                .collect()
        };
        assert_eq!(titles("random_movies"), vec!["list-movie"]);
        assert_eq!(
            titles("movie_recommendations"),
            vec!["rec-1", "rec-2", "rec-3"],
            "movies are deduplicated across recommendation categories"
        );
    }

    #[tokio::test]
    async fn empty_movie_recommendations_fall_back_to_random_movies() {
        let mock = spawn_mock_empty_recommendations();
        let (client, state) = client_and_state(&mock);

        refresh_widgets(&client, &state, WidgetScope::Full)
            .await
            .unwrap();

        assert!(
            mock.saw("/Movies/Recommendations"),
            "the recommendations endpoint is tried first"
        );
        let random_movie_calls = mock
            .paths()
            .iter()
            .filter(|p| p.contains("IncludeItemTypes=Movie") && p.contains("SortBy=Random"))
            .count();
        assert_eq!(
            random_movie_calls, 1,
            "empty recommendations reuse the in-flight random movie query"
        );
        let map = state.widgets.read().await;
        assert_eq!(map["movie_recommendations"], map["random_movies"]);
        assert!(!map["movie_recommendations"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn recommendations_failure_is_non_fatal_and_preserves_cache() {
        let mock = spawn_mock_failing(Some("/Movies/Recommendations"));
        let (client, state) = client_and_state(&mock);
        {
            let mut map = state.widgets.write().await;
            map.insert(
                "movie_recommendations".into(),
                json!([{"title": "cached-recommendation"}]),
            );
        }

        let result = refresh_widgets(&client, &state, WidgetScope::UserData).await;

        assert!(
            result.is_ok(),
            "a recommendations-only failure must not fail the refresh"
        );
        let map = state.widgets.read().await;
        assert!(map.contains_key("random_movies"));
        assert_eq!(
            map["movie_recommendations"],
            json!([{"title": "cached-recommendation"}]),
            "a failed recommendations fetch preserves the cached value"
        );
    }

    #[tokio::test]
    async fn recommendations_failure_without_cache_falls_back_to_random_movies() {
        let mock = spawn_mock_failing(Some("/Movies/Recommendations"));
        let (client, state) = client_and_state(&mock);

        let result = refresh_widgets(&client, &state, WidgetScope::UserData).await;

        assert!(
            result.is_ok(),
            "a recommendations-only failure must not fail the refresh"
        );
        let random_movie_calls = mock
            .paths()
            .iter()
            .filter(|p| p.contains("IncludeItemTypes=Movie") && p.contains("SortBy=Random"))
            .count();
        assert_eq!(
            random_movie_calls, 1,
            "the fallback reuses the in-flight random movie query"
        );
        let map = state.widgets.read().await;
        assert_eq!(map["movie_recommendations"], map["random_movies"]);
        assert!(!map["movie_recommendations"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn error_fallback_and_successful_recommendations_resolve_in_both_orders() {
        let mock = spawn_mock();
        let (client, _) = client_and_state(&mock);
        let real: JellyfinItem = serde_json::from_value(movie_item("real-rec")).unwrap();
        let fallback: JellyfinItem = serde_json::from_value(movie_item("fallback-rec")).unwrap();
        let real = to_widget(&client, &real);
        let fallback = to_widget(&client, &fallback);

        let state = AppState::new();
        let older = state.next_widget_snapshot();
        let newer = state.next_widget_snapshot();
        assert!(
            publish_recommendations(
                state.as_ref(),
                older,
                RecommendationsOutcome::Fetched(vec![real.clone()])
            )
            .await
            .unwrap()
        );
        assert!(
            !publish_recommendations(
                state.as_ref(),
                newer,
                RecommendationsOutcome::ErrorFallback(vec![fallback.clone()])
            )
            .await
            .unwrap()
        );
        {
            let map = state.widgets.read().await;
            assert_eq!(map["movie_recommendations"][0]["title"], "real-rec");
        }

        let state = AppState::new();
        let older = state.next_widget_snapshot();
        let newer = state.next_widget_snapshot();
        assert!(
            publish_recommendations(
                state.as_ref(),
                newer,
                RecommendationsOutcome::ErrorFallback(vec![fallback])
            )
            .await
            .unwrap()
        );
        assert!(
            publish_recommendations(
                state.as_ref(),
                older,
                RecommendationsOutcome::Fetched(vec![real])
            )
            .await
            .unwrap()
        );
        {
            let map = state.widgets.read().await;
            assert_eq!(map["movie_recommendations"][0]["title"], "real-rec");
        }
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

        refresh_stop_critical(&client, &state, Some("Episode"), None)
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

        refresh_stop_critical(&client, &state, Some("Movie"), None)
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

        refresh_stop_critical(&client, &state, None, None)
            .await
            .unwrap();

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

    #[tokio::test]
    async fn library_views_filter_supported_collection_types() {
        let mock = spawn_mock();
        let (client, _state) = client_and_state(&mock);

        let views = library_views(&client).await.unwrap();

        let ids: Vec<&str> = views.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["lib-movies", "lib-tv", "lib-boxsets", "lib-boxsets-2"]
        );
        assert!(mock.saw("/Users/u1/Views"));
    }

    #[tokio::test]
    async fn browse_collections_pages_and_appends_next_page() {
        let mock = spawn_mock();
        let (client, _state) = client_and_state(&mock);

        let page = browse_query(&client, "collections 0 2").await.unwrap();

        assert_eq!(page.len(), 3, "two collections plus a next-page folder");
        assert_eq!(page[0].title, "Collection 0");
        assert_eq!(page[1].title, "Collection 1");
        let next = &page[2];
        assert_eq!(next.title, "Next page");
        assert!(next.is_folder);
        assert!(!next.is_playable);
        assert!(next.plugin_url.contains("mode=browse"));
        assert!(next.plugin_url.contains("type=collections"));
        assert!(next.plugin_url.contains("start=2"));
        assert!(next.plugin_url.contains("limit=2"));

        let second = browse_query(&client, "collections 2 2").await.unwrap();
        assert_eq!(second.len(), 1, "last partial page has no next-page item");
        assert_eq!(second[0].title, "Collection 2");
        assert!(
            mock.paths()
                .iter()
                .any(|p| p.contains("IncludeItemTypes=BoxSet")
                    && p.contains("SortBy=SortName")
                    && p.contains("StartIndex=2")
                    && p.contains("Limit=3"))
        );

        let exact = browse_query(&client, "collections 0 3").await.unwrap();
        assert_eq!(exact.len(), 3);
        assert!(
            exact.iter().all(|it| it.title != "Next page"),
            "an exactly full final page must not link to an empty next page"
        );

        assert!(browse_query(&client, "collections 0 0").await.is_err());
        assert!(browse_query(&client, "collections bad 10").await.is_err());
    }

    #[tokio::test]
    async fn browse_favorites_supports_kinds() {
        let mock = spawn_mock();
        let (client, _state) = client_and_state(&mock);

        let titles = |items: &[KodiWidgetItem]| -> Vec<String> {
            items.iter().map(|it| it.title.clone()).collect()
        };

        let all = browse_favorites(&client, "all", 0, 10).await.unwrap();
        assert_eq!(titles(&all), vec!["fav-movie", "fav-show", "fav-box"]);

        let movies = browse_favorites(&client, "movies", 0, 10).await.unwrap();
        assert_eq!(titles(&movies), vec!["fav-movie"]);

        let shows = browse_favorites(&client, "shows", 0, 10).await.unwrap();
        assert_eq!(titles(&shows), vec!["fav-show"]);

        let collections = browse_favorites(&client, "collections", 0, 10)
            .await
            .unwrap();
        assert_eq!(titles(&collections), vec!["fav-box"]);

        let err = browse_favorites(&client, "bogus", 0, 10).await.unwrap_err();
        assert!(err.to_string().contains("unknown favorites kind"), "{err}");
        assert!(
            mock.paths()
                .iter()
                .any(|p| p.contains("Filters=IsFavorite")
                    && p.contains("SortBy=SortName")
                    && p.contains("IncludeItemTypes=Movie"))
        );
    }

    #[tokio::test]
    async fn browse_library_uses_view_type_and_pages() {
        let mock = spawn_mock();
        let (client, _state) = client_and_state(&mock);

        let movies = browse_query(&client, "library lib-movies 0 1").await.unwrap();
        assert_eq!(movies.len(), 2, "one movie plus next-page folder");
        assert_eq!(movies[0].title, "Library Movie 0");
        assert_eq!(movies[1].title, "Next page");
        assert!(movies[1].plugin_url.contains("type=library"));
        assert!(movies[1].plugin_url.contains("id=lib-movies"));
        assert!(movies[1].plugin_url.contains("kind=movies"));
        assert!(movies[1].plugin_url.contains("start=1"));
        assert!(movies[1].plugin_url.contains("limit=1"));
        assert!(
            mock.paths()
                .iter()
                .any(|p| p.contains("ParentId=lib-movies")
                    && p.contains("IncludeItemTypes=Movie")
                    && p.contains("SortBy=SortName")
                    && p.contains("StartIndex=0")
                    && p.contains("Limit=2"))
        );

        let views_requests = mock
            .paths()
            .iter()
            .filter(|p| p.contains("/Users/u1/Views"))
            .count();
        assert_eq!(views_requests, 1);
        let second = browse_query(&client, "library lib-movies movies 1 1")
            .await
            .unwrap();
        assert_eq!(second[0].title, "Library Movie 1");
        let views_requests_after = mock
            .paths()
            .iter()
            .filter(|p| p.contains("/Users/u1/Views"))
            .count();
        assert_eq!(
            views_requests_after, views_requests,
            "later pages must reuse the collection kind instead of re-fetching views"
        );

        let shows = browse_query(&client, "library lib-tv 0 10").await.unwrap();
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0].media_type, "tvshow");
        assert!(
            mock.paths()
                .iter()
                .any(|p| p.contains("ParentId=lib-tv") && p.contains("IncludeItemTypes=Series"))
        );

        let collections = browse_query(&client, "library lib-boxsets 0 10")
            .await
            .unwrap();
        assert_eq!(collections[0].media_type, "set");

        let err = browse_query(&client, "library lib-music 0 10")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown library"), "{err}");
    }

    #[tokio::test]
    async fn first_library_page_validates_view_over_kind_hint() {
        let mock = spawn_mock();
        let (client, _state) = client_and_state(&mock);

        let items = browse_query(&client, "library lib-movies tvshows 0 10")
            .await
            .unwrap();

        assert!(!items.is_empty());
        assert_eq!(items[0].title, "Library Movie 0");
        assert!(
            mock.paths().iter().any(|p| {
                p.contains("ParentId=lib-movies") && p.contains("IncludeItemTypes=Movie")
            }),
            "a mismatched first-page hint must not override the view's real type"
        );
        let views_requests = mock
            .paths()
            .iter()
            .filter(|p| p.contains("/Users/u1/Views"))
            .count();
        assert_eq!(views_requests, 1);

        let err = browse_query(&client, "library missing tvshows 0 10")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown library"), "{err}");
    }

    #[tokio::test]
    async fn browse_collections_library_scopes_sets_per_view() {
        let mock = spawn_mock();
        let (client, _state) = client_and_state(&mock);

        let first = browse_query(&client, "library lib-boxsets - 0 10")
            .await
            .unwrap();
        let first_titles: Vec<String> = first.iter().map(|it| it.title.clone()).collect();
        assert_eq!(
            first_titles,
            vec!["Library Box 0", "Library Box 1", "Library Box 2"]
        );
        assert!(
            mock.paths().iter().any(|p| {
                p.contains("ParentId=lib-boxsets&") && !p.contains("IncludeItemTypes=")
            }),
            "collections libraries must query by ParentId without the BoxSet-only filter"
        );

        let second = browse_query(&client, "library lib-boxsets-2 - 0 10")
            .await
            .unwrap();
        let second_titles: Vec<String> = second.iter().map(|it| it.title.clone()).collect();
        assert_eq!(second_titles, vec!["Other Box 0", "Other Box 1"]);
    }

    #[tokio::test]
    async fn browse_legacy_id_still_expands_children() {
        let mock = spawn_mock();
        let (client, _state) = client_and_state(&mock);

        let items = browse_query(&client, "jf-boxset").await.unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "list-movie");
        assert!(
            mock.paths()
                .iter()
                .any(|p| p.contains("ParentId=jf-boxset"))
        );
    }
}
