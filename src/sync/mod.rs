pub mod schema;

use crate::auth::normalize_user_id;
use crate::config::Config;
use crate::error::{JellyError, Result};
use crate::jellyfin::JellyfinClient;
use crate::jellyfin::types::JellyfinItem;
use crate::state::{AppState, LibraryUpgradeNotice, WidgetScope};
use crate::widgets;
use chrono::Utc;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use schema::{
    FkCache, LibraryIdentity, MapDb, MapRebuildPlan, apply_item_userdata, bulk_insert_items,
    delete_mapped, finalize_staging_db, insert_live_items, open_staging_db,
    prepare_swap_backup, publish_staged_file, refresh_item_versions, remove_database_file,
    replace_boxset_membership, restore_from_backup, rewrite_art_urls_in_place, stage_map_rebuild,
    swap_backup_path, swap_into_place_with_snapshot,
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Full metadata for roots (movies/series/boxsets). Multi-version MediaSources are
/// fetched in batched chunks by `attach_movie_versions` so every page avoids duplicating MediaStreams.
const SYNC_FIELDS_ROOTS: &str = "DateCreated,PremiereDate,CommunityRating,OfficialRating,Genres,Studios,People,Overview,ProviderIds,RunTimeTicks,UserData,PrimaryVersionId,ParentId,SeriesId,SeasonId,ParentIndexNumber,IndexNumber,ProductionYear,MediaStreams,MediaSourceCount,Taglines,OriginalTitle,Tags,ProductionLocations,RemoteTrailers,SortName,Status,ImageTags,BackdropImageTags,VoteCount";

/// Full metadata for movies / series / boxsets (People joins are expensive on episodes).
const SYNC_FIELDS_FULL: &str = "DateCreated,PremiereDate,CommunityRating,OfficialRating,Genres,Studios,People,Overview,ProviderIds,RunTimeTicks,UserData,PrimaryVersionId,ParentId,SeriesId,SeasonId,ParentIndexNumber,IndexNumber,ProductionYear,MediaStreams,MediaSourceCount,Taglines,OriginalTitle,Tags,ProductionLocations,RemoteTrailers,SortName,Status,ImageTags,BackdropImageTags,VoteCount";

/// Lean fields for Season — no People/Studios/Genres (Episodes use SYNC_FIELDS_FULL).
const SYNC_FIELDS_LEAN: &str = "DateCreated,PremiereDate,CommunityRating,OfficialRating,Overview,ProviderIds,RunTimeTicks,UserData,PrimaryVersionId,ParentId,SeriesId,SeasonId,ParentIndexNumber,IndexNumber,ProductionYear,MediaStreams";

/// Commit SQLite every N items inside a pass (fewer fsyncs on eMMC).
const SQLITE_COMMIT_EVERY: usize = 4500;

/// KodiSyncQueue stamps an add when it is queued, then publishes after this inactivity delay.
/// A checkpoint taken at request time can sit past an item that is not visible yet.
/// The delay comes from `Config::kodisync_publish_delay_secs` via `AppState::tuning()`.
fn delta_checkpoint_at(started: chrono::DateTime<Utc>, delay_secs: i64) -> String {
    let delay = chrono::Duration::try_seconds(delay_secs.max(0))
        .unwrap_or_else(chrono::Duration::zero);
    started
        .checked_sub_signed(delay)
        .unwrap_or(started)
        .to_rfc3339()
}

/// Refuse to replace a populated library with a suspiciously smaller build (partial
/// server response / wrong server), which would make items vanish until the next sync.
fn should_abort_swap(previous_count: u64, current_count: u64) -> bool {
    previous_count > 0 && (current_count as f64) < previous_count as f64 * 0.5
}

fn should_abort_swap_for_rebuild(
    previous_count: u64,
    current_count: u64,
    confirmed_rebuild: bool,
) -> bool {
    !confirmed_rebuild && should_abort_swap(previous_count, current_count)
}

/// Distinct item ids in the rebuilt map. Compared against the live map row count so both
/// sides use the same counting rules (not processed-item counts from the passes).
fn distinct_map_item_count(rows: &[schema::MapEntry]) -> u64 {
    let mut ids = std::collections::HashSet::with_capacity(rows.len());
    ids.extend(rows.iter().map(|r| r.jellyfin_id.as_str()));
    ids.len() as u64
}

/// Removes a partial staging DB on any exit path, including cancellation and a future
/// dropped during shutdown. Only this run's staging file is touched; the live DB is untouched.
struct StagingCleanup {
    path: PathBuf,
    lock_path: PathBuf,
    lock: std::fs::File,
}

impl StagingCleanup {
    fn create(path: PathBuf) -> Result<Self> {
        let lock_path = staging_lock_path(&path);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lock.lock()?;
        Ok(Self {
            path,
            lock_path,
            lock,
        })
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        remove_staging_sidecars(&self.path);
        let _ = self.lock.unlock();
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

fn remove_staging_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(sidecar);
    }
}

fn staging_db_path(staging_dir: &Path, target_stem: &str) -> PathBuf {
    staging_dir.join(format!(
        "{target_stem}_jellykodi_staging_{}_{}.db",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ))
}

fn staging_lock_path(path: &Path) -> PathBuf {
    path.with_extension("db.lock")
}

fn reclaim_abandoned_staging_files(staging_dir: &Path, target_stem: &str) {
    let prefix = format!("{target_stem}_jellykodi_staging_");
    let Ok(entries) = std::fs::read_dir(staging_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".db") {
            continue;
        }
        let lock_path = staging_lock_path(&path);
        let Ok(lock) = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        else {
            continue;
        };
        if lock.try_lock().is_ok() {
            let _ = std::fs::remove_file(&path);
            remove_staging_sidecars(&path);
            let _ = lock.unlock();
            let _ = std::fs::remove_file(&lock_path);
        }
    }
}

fn acquire_swap_lock(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

struct BlockingSwapGuard(Arc<AppState>);

impl BlockingSwapGuard {
    fn new(state: Arc<AppState>) -> Self {
        state.begin_db_swap();
        Self(state)
    }
}

impl Drop for BlockingSwapGuard {
    fn drop(&mut self) {
        self.0.finish_db_swap();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IdentityCheck {
    Ready,
    Rebuild(LibraryIdentity),
    Unresolved,
}

/// True before serving account-bound IPC when the on-disk library may belong to a
/// different account/identity than the configured one (or a rebuild is pending).
/// `probed_server_id` is the current server's public ID when the startup probe
/// succeeded; it is preferred over `config.server_id` (which may be absent/stale).
pub fn identity_transition_required(cfg: &Config, probed_server_id: Option<&str>) -> bool {
    if cfg.pending_library_rebuild {
        return true;
    }
    if force_rebuild_marker_requested(cfg) {
        return true;
    }
    match MapDb::map_row_count(&cfg.map_db_path) {
        Ok(0) => return false,
        Ok(_) => {}
        Err(_) => return true,
    }
    match MapDb::library_identity(&cfg.map_db_path) {
        Ok(Some(stored)) => {
            if normalize_user_id(&stored.user_id) != normalize_user_id(&cfg.user_id) {
                return true;
            }
            let expected_server_id = probed_server_id
                .filter(|s| !s.is_empty())
                .or(cfg.server_id.as_deref().filter(|s| !s.is_empty()));
            match expected_server_id {
                Some(server_id) => stored.server_id != server_id,
                None => true,
            }
        }
        Ok(None) => true,
        Err(_) => true,
    }
}

/// Resolve the server identity used for the playback account key at startup.
/// The live probe wins; otherwise recover the last verified library identity so
/// offline restarts keep the same key; finally fall back to the configured ID.
pub fn resolve_startup_server_id(
    cfg: &Config,
    probed_server_id: Option<&str>,
) -> Option<String> {
    if let Some(id) = probed_server_id.filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    let configured_id = cfg.server_id.as_deref().filter(|s| !s.is_empty());
    if let Ok(Some(identity)) = MapDb::library_identity(&cfg.map_db_path)
        && !identity.server_id.is_empty()
        && normalize_user_id(&identity.user_id) == normalize_user_id(&cfg.user_id)
        && configured_id.is_none_or(|id| id == identity.server_id.as_str())
    {
        return Some(identity.server_id);
    }
    configured_id.map(str::to_string)
}

/// Refresh the client's playback account key from the library identity that
/// publication now matches. Returns false when the identity is unavailable
/// (read error or absent), so callers keep the transition fence and retry.
#[derive(Serialize, Deserialize, Default)]
struct EndpointSessionBindings {
    server_id: String,
    sessions: Vec<String>,
}

fn load_endpoint_session_bindings(map_path: &Path) -> Option<EndpointSessionBindings> {
    let raw = MapDb::get_meta_strict(map_path, "endpoint_session_bindings")
        .ok()
        .flatten()?;
    if raw.is_empty() || raw == "0" {
        return None;
    }
    serde_json::from_str(&raw).ok()
}

pub(crate) fn persist_endpoint_session_bindings(
    map_path: &Path,
    server_id: &str,
    session_ids: &[String],
) {
    if server_id.is_empty() {
        return;
    }
    let _swap_lock = schema::acquire_map_swap_lock(map_path).ok();
    let mut bindings = match load_endpoint_session_bindings(map_path) {
        Some(bindings) if bindings.server_id == server_id => bindings,
        _ => EndpointSessionBindings {
            server_id: server_id.to_string(),
            sessions: Vec::new(),
        },
    };
    for session_id in session_ids {
        if !session_id.is_empty() && !bindings.sessions.iter().any(|s| s == session_id) {
            bindings.sessions.push(session_id.clone());
        }
    }
    if bindings.sessions.len() > 64 {
        let excess = bindings.sessions.len() - 64;
        bindings.sessions.drain(0..excess);
    }
    let value = if bindings.sessions.is_empty() {
        "0".to_string()
    } else {
        match serde_json::to_string(&bindings) {
            Ok(value) => value,
            Err(e) => {
                warn!("failed to serialize endpoint session bindings: {e}");
                return;
            }
        }
    };
    if let Err(e) = MapDb::set_meta(map_path, "endpoint_session_bindings", &value) {
        warn!("failed to persist endpoint session bindings: {e}");
    }
}

pub(crate) fn clear_endpoint_session_bindings(map_path: &Path) {
    let _swap_lock = schema::acquire_map_swap_lock(map_path).ok();
    let _ = MapDb::set_meta(map_path, "endpoint_session_bindings", "0");
}

pub(crate) fn verify_endpoint_session_binding(
    map_path: &Path,
    server_id: &str,
    session_id: &str,
) -> bool {
    if server_id.is_empty() || session_id.is_empty() {
        return false;
    }
    load_endpoint_session_bindings(map_path).is_some_and(|bindings| {
        bindings.server_id == server_id && bindings.sessions.iter().any(|s| s == session_id)
    })
}

async fn sync_client_identity_from_map(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
) -> bool {
    let client = client.clone();
    let cfg = cfg.clone();
    let state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        sync_client_identity_from_map_blocking(&client, &cfg, &state)
    })
    .await
    {
        Ok(result) => result,
        Err(e) => {
            warn!("sync_client_identity_from_map join failed: {e}");
            false
        }
    }
}

fn sync_client_identity_from_map_blocking(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
) -> bool {
    match MapDb::library_identity(&cfg.map_db_path) {
        Ok(Some(identity)) if !identity.server_id.is_empty() => {
            client.adopt_server_identity(&identity.server_id);
            let endpoint_key = client.endpoint_fallback_key();
            if client.account_key_matches(&endpoint_key) {
                let bound = state.bind_unbound_playback_provenance(&identity.server_id);
                persist_endpoint_session_bindings(&cfg.map_db_path, &identity.server_id, &bound);
            } else {
                clear_endpoint_session_bindings(&cfg.map_db_path);
            }
            true
        }
        _ => false,
    }
}

async fn clear_transition_fence(client: &JellyfinClient, state: &Arc<AppState>) {
    let deferred = state.clear_transition_and_take_deferred();
    crate::ipc::replay_deferred_terminals(deferred, client, state).await;
}

async fn resolve_library_identity_check(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
) -> IdentityCheck {
    let info = match client.public_server_info().await {
        Ok(info) => info,
        Err(e) => {
            warn!("library identity probe failed: {e}");
            return IdentityCheck::Unresolved;
        }
    };
    if info.id.is_empty() {
        warn!("server info missing Id; deferring library identity check");
        return IdentityCheck::Unresolved;
    }
    let current = LibraryIdentity {
        server_id: info.id,
        user_id: cfg.user_id.clone(),
        server_url: cfg.server_url.clone(),
    };
    match MapDb::library_identity(&cfg.map_db_path) {
        Ok(None) => {
            if let Err(e) = MapDb::set_library_identity(&cfg.map_db_path, &current) {
                warn!("failed to adopt library identity: {e}");
                return IdentityCheck::Unresolved;
            }
            IdentityCheck::Ready
        }
        Ok(Some(stored)) => {
            let same_user =
                normalize_user_id(&stored.user_id) == normalize_user_id(&current.user_id);
            if stored.server_id != current.server_id || !same_user {
                state.set_transition_identity_server_id(Some(current.server_id.clone()));
                IdentityCheck::Rebuild(current)
            } else if stored.server_url != current.server_url && !stored.server_url.is_empty() {
                let updated = match find_existing_myvideos_path(&cfg.kodi_db_dir) {
                    Ok(Some(path)) => match rewrite_art_urls_in_place(
                        &path,
                        &stored.server_url,
                        &current.server_url,
                    ) {
                        Ok(updated) => updated,
                        Err(e) => {
                            warn!("failed to rewrite art URLs: {e}");
                            return IdentityCheck::Unresolved;
                        }
                    },
                    Ok(None) => 0,
                    Err(e) => {
                        warn!("failed to inspect library database for art rewrite: {e}");
                        return IdentityCheck::Unresolved;
                    }
                };
                info!(
                    updated,
                    old = %stored.server_url,
                    new = %current.server_url,
                    "rewrote stored art URLs for new server address"
                );
                if let Err(e) = MapDb::set_library_identity(&cfg.map_db_path, &current) {
                    warn!("failed to update library server_url: {e}");
                    return IdentityCheck::Unresolved;
                }
                state.bump_library_gen();
                IdentityCheck::Ready
            } else {
                IdentityCheck::Ready
            }
        }
        Err(e) => {
            warn!("failed to read library identity: {e}");
            IdentityCheck::Unresolved
        }
    }
}

fn retry_backoff_delay(failures: u32) -> tokio::time::Duration {
    let shift = failures.saturating_sub(1).min(5);
    let secs = 3u64.saturating_mul(1u64 << shift).min(60);
    tokio::time::Duration::from_secs(secs)
}

fn schedule_retry_backoff(failures: &mut u32, retry_at: &mut Option<Instant>) {
    *failures = failures.saturating_add(1);
    *retry_at = Some(Instant::now() + retry_backoff_delay(*failures));
}

fn schedule_transition_retry(
    state: &Arc<AppState>,
    failures: &mut u32,
    retry_at: &mut Option<Instant>,
) {
    schedule_retry_backoff(failures, retry_at);
    state.request_resync();
}

/// Fence deltas and back off after a publication-recovery failure during a
/// format upgrade without queuing a general manual resync, so recovery keeps
/// format-upgrade ownership intact.
fn schedule_format_upgrade_recovery_retry(
    state: &Arc<AppState>,
    recovery_pending: &mut bool,
    block_delta: &mut bool,
    failures: &mut u32,
    retry_at: &mut Option<Instant>,
) {
    *recovery_pending = true;
    *block_delta = true;
    state.set_library_transition_pending(true);
    schedule_retry_backoff(failures, retry_at);
}

fn schedule_fenced_rebuild_retry(
    state: &Arc<AppState>,
    failures: &mut u32,
    retry_at: &mut Option<Instant>,
    error: &JellyError,
) {
    if error
        .to_string()
        .contains("aborted swap to protect the live library")
    {
        *failures = failures.saturating_add(1);
        *retry_at = Some(Instant::now() + std::time::Duration::from_secs(60));
        state.request_resync();
    } else {
        schedule_transition_retry(state, failures, retry_at);
    }
}

fn is_sqlite_busy_error(err: &JellyError) -> bool {
    matches!(
        err,
        JellyError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn is_recoverable_sync_error(err: &JellyError) -> bool {
    matches!(err, JellyError::Offline | JellyError::Deferred(_))
        || is_sqlite_busy_error(err)
        || is_transient_error(err)
}

const LIBRARY_FORMAT_UPGRADE_MAX_FAILURES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryFormatAction {
    UpToDate,
    UpgradeNeeded { stored: u32, target: u32 },
    DowngradeDetected { stored: u32, current: u32 },
    InvalidOrUnreadable,
}

fn classify_library_format_version(
    raw: Result<Option<String>>,
    current: u32,
) -> LibraryFormatAction {
    match raw {
        Ok(None) => LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: current,
        },
        Ok(Some(value)) => match value.trim().parse::<u32>() {
            Ok(stored) if stored == current => LibraryFormatAction::UpToDate,
            Ok(stored) if stored < current => LibraryFormatAction::UpgradeNeeded {
                stored,
                target: current,
            },
            Ok(stored) => LibraryFormatAction::DowngradeDetected { stored, current },
            Err(_) => LibraryFormatAction::InvalidOrUnreadable,
        },
        Err(_) => LibraryFormatAction::InvalidOrUnreadable,
    }
}

fn evaluate_library_format_upgrade(cfg: &Config) -> LibraryFormatAction {
    let raw = MapDb::get_meta_strict(&cfg.map_db_path, schema::LIBRARY_FORMAT_VERSION_META_KEY);
    classify_library_format_version(raw, schema::LIBRARY_FORMAT_VERSION)
}

fn should_check_library_format_upgrade(
    checked: bool,
    map_empty: bool,
    force_rebuild_marker: bool,
    recovery_pending: bool,
    recovery_resync_required: bool,
    force_identity_rebuild: bool,
) -> bool {
    !checked
        && !map_empty
        && !force_rebuild_marker
        && !recovery_pending
        && !recovery_resync_required
        && !force_identity_rebuild
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormatUpgradeErrorOutcome {
    Cancelled,
    RecoveryPending,
    Deferred,
    Transient,
    HardRetry {
        attempts: u32,
        delay: tokio::time::Duration,
    },
    Capped {
        attempts: u32,
    },
}

fn clear_format_upgrade_silent(state: &Arc<AppState>, format_upgrade: &mut FormatUpgradeState) {
    format_upgrade.clear_silent();
    state.set_library_upgrade_pending(false);
}

#[derive(Debug, Default)]
struct FormatUpgradeState {
    checked: bool,
    pending: bool,
    hard_failures: u32,
}

impl FormatUpgradeState {
    fn mark_checked_result(&mut self, action: LibraryFormatAction) {
        self.checked = true;
        match action {
            LibraryFormatAction::UpgradeNeeded { stored, target } => {
                info!(
                    stored,
                    target,
                    "library format version upgrade needed; scheduling non-destructive background refresh"
                );
                self.pending = true;
                self.hard_failures = 0;
            }
            LibraryFormatAction::UpToDate => {
                info!("library format version is up to date");
                self.pending = false;
                self.hard_failures = 0;
            }
            LibraryFormatAction::DowngradeDetected { stored, current } => {
                warn!(
                    stored,
                    current,
                    "library format version is newer than this binary; skipping automatic refresh"
                );
                self.pending = false;
                self.hard_failures = 0;
            }
            LibraryFormatAction::InvalidOrUnreadable => {
                warn!(
                    "library format version metadata is invalid or unreadable; skipping automatic refresh"
                );
                self.pending = false;
                self.hard_failures = 0;
            }
        }
    }

    fn record_success(&mut self) {
        self.pending = false;
        self.hard_failures = 0;
    }

    fn clear_silent(&mut self) {
        self.pending = false;
        self.hard_failures = 0;
    }

    fn record_error(&mut self, err: &JellyError) -> FormatUpgradeErrorOutcome {
        if matches!(err, JellyError::Cancelled) {
            return FormatUpgradeErrorOutcome::Cancelled;
        }
        if matches!(err, JellyError::RecoveryPending(_)) {
            return FormatUpgradeErrorOutcome::RecoveryPending;
        }
        if matches!(err, JellyError::Deferred(_)) {
            return FormatUpgradeErrorOutcome::Deferred;
        }
        if is_recoverable_sync_error(err) {
            return FormatUpgradeErrorOutcome::Transient;
        }
        self.hard_failures = self.hard_failures.saturating_add(1);
        if self.hard_failures >= LIBRARY_FORMAT_UPGRADE_MAX_FAILURES {
            self.pending = false;
            FormatUpgradeErrorOutcome::Capped {
                attempts: self.hard_failures,
            }
        } else {
            FormatUpgradeErrorOutcome::HardRetry {
                attempts: self.hard_failures,
                delay: retry_backoff_delay(self.hard_failures),
            }
        }
    }
}

pub fn untagged_playback_blocked(cfg: &Config) -> bool {
    MapDb::get_meta(&cfg.map_db_path, "untagged_playback_blocked")
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
}

pub fn mark_untagged_playback_blocked(cfg: &Config) {
    if MapDb::map_row_count(&cfg.map_db_path)
        .ok()
        .is_some_and(|n| n > 0)
    {
        let _ = MapDb::set_meta(&cfg.map_db_path, "untagged_playback_blocked", "1");
    }
}

fn force_rebuild_marker_token(cfg: &Config) -> Result<Option<String>> {
    Ok(MapDb::get_meta_strict(&cfg.map_db_path, "force_rebuild")?
        .filter(|value| !value.is_empty() && value != "0"))
}

fn force_rebuild_marker_requested(cfg: &Config) -> bool {
    match force_rebuild_marker_token(cfg) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(e) => {
            warn!("force_rebuild marker read failed; keeping rebuild scheduled: {e}");
            true
        }
    }
}

async fn take_force_rebuild_marker(cfg: &Config) -> Option<String> {
    let cfg = cfg.clone();
    match tokio::task::spawn_blocking(move || take_force_rebuild_marker_blocking(&cfg)).await {
        Ok(token) => token,
        Err(e) => {
            warn!("take_force_rebuild_marker join failed: {e}");
            None
        }
    }
}

fn take_force_rebuild_marker_blocking(cfg: &Config) -> Option<String> {
    let _swap_lock = schema::acquire_map_swap_lock(&cfg.map_db_path).ok();
    match force_rebuild_marker_token(cfg) {
        Ok(token) => token,
        Err(e) => {
            warn!("force_rebuild marker read failed before rebuild: {e}");
            None
        }
    }
}

#[cfg(test)]
thread_local! {
    static FINISH_MARKER_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

async fn finish_rebuild_markers(
    cfg: &Config,
    active_token: Option<&str>,
) -> Option<bool> {
    let cfg = cfg.clone();
    let active_token = active_token.map(str::to_string);
    match tokio::task::spawn_blocking(move || {
        finish_rebuild_markers_blocking(&cfg, active_token.as_deref())
    })
    .await
    {
        Ok(result) => result,
        Err(e) => {
            warn!("finish_rebuild_markers join failed: {e}");
            None
        }
    }
}

fn finish_rebuild_markers_blocking(cfg: &Config, active_token: Option<&str>) -> Option<bool> {
    let _swap_lock = schema::acquire_map_swap_lock(&cfg.map_db_path).ok();
    let current_token = match force_rebuild_marker_token(cfg) {
        Ok(token) => token,
        Err(e) => {
            warn!("force_rebuild marker read failed; deferring marker clear: {e}");
            return None;
        }
    };
    let requested_again = match (&current_token, active_token) {
        (Some(current), Some(active)) => current != active,
        (Some(_), None) => true,
        (None, _) => false,
    };
    #[cfg(test)]
    FINISH_MARKER_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
    if requested_again {
        // Leave the newer map marker set so a restart before the follow-up
        // rebuild still sees the request.
        if let Err(e) = cfg.clear_pending_library_rebuild() {
            warn!("failed to clear pending library rebuild flag: {e}");
        }
    } else {
        clear_rebuild_markers(cfg);
    }
    Some(requested_again)
}

fn clear_rebuild_markers(cfg: &Config) {
    let _ = MapDb::set_meta(&cfg.map_db_path, "force_rebuild", "0");
    if let Err(e) = cfg.clear_pending_library_rebuild() {
        warn!("failed to clear pending library rebuild flag: {e}");
    }
}

fn map_rebuild_staging_path(map_path: &Path) -> PathBuf {
    let file_name = map_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("jellykodi_map.db");
    map_path.with_file_name(format!(
        ".{file_name}.rebuild.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PublicationPhase {
    Prepared,
    VideoInstalled,
    Rollback,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PublicationJournal {
    publication_id: String,
    phase: PublicationPhase,
    target_video: PathBuf,
    staging_video: PathBuf,
    target_map: PathBuf,
    staging_map: PathBuf,
    backup: PathBuf,
    target_existed: bool,
    backup_created: bool,
}

pub fn publication_journal_path(map_path: &Path) -> PathBuf {
    let file_name = map_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("jellykodi_map.db");
    map_path.with_file_name(format!("{file_name}.publish.json"))
}

/// Lock path derived from the map path alone so recovery can serialize journal
/// read/validate/act against publishers without reading the journal first.
fn publication_lock_path(map_path: &Path) -> PathBuf {
    let mut path = publication_journal_path(map_path).into_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

fn begin_rollback(journal_path: &Path, journal: &mut PublicationJournal) -> Result<()> {
    journal.phase = PublicationPhase::Rollback;
    write_publication_journal(journal_path, journal)
}

#[cfg(test)]
thread_local! {
    static FAIL_PARENT_DIR_SYNC: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
static FAIL_PARENT_DIR_SYNC_GLOBAL: std::sync::Mutex<Vec<PathBuf>> =
    std::sync::Mutex::new(Vec::new());

fn sync_parent_dir(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(test)]
    let injected = FAIL_PARENT_DIR_SYNC.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|fail_dir| fail_dir == parent)
    });
    #[cfg(test)]
    let injected_global = FAIL_PARENT_DIR_SYNC_GLOBAL
        .lock()
        .map(|dirs| dirs.iter().any(|fail_dir| fail_dir == parent))
        .unwrap_or(false);
    #[cfg(test)]
    if injected || injected_global {
        return Err(std::io::Error::other("injected parent dir sync failure").into());
    }
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn write_publication_journal(path: &Path, journal: &PublicationJournal) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("publication.json");
    let tmp = parent.join(format!(
        ".{file_name}.tmp.{}",
        uuid::Uuid::new_v4().simple()
    ));
    let data = serde_json::to_vec_pretty(journal)?;
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        sync_parent_dir(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_JOURNAL_REMOVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn remove_publication_journal_checked(path: &Path) -> Result<()> {
    #[cfg(test)]
    if FAIL_NEXT_JOURNAL_REMOVE.with(|flag| flag.replace(false)) {
        return Err(std::io::Error::other("injected journal removal failure").into());
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    sync_parent_dir(path)
}

fn remove_with_sidecars(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut candidate = path.as_os_str().to_os_string();
        candidate.push(suffix);
        let _ = std::fs::remove_file(candidate);
    }
}

fn cleanup_publication_staging(journal: &PublicationJournal) {
    for path in [&journal.staging_video, &journal.staging_map] {
        remove_with_sidecars(path);
        let _ = std::fs::remove_file(staging_lock_path(path));
    }
}

/// Clean up after a Deferred swap that never modified the live target. If the
/// Prepared journal cannot be removed, deltas must stay blocked so a later
/// recovery cannot roll the video database back.
fn abort_deferred_publication(journal: &PublicationJournal, journal_path: &Path) -> Result<()> {
    cleanup_publication_staging(journal);
    remove_publication_journal_checked(journal_path).map_err(|e| {
        JellyError::RecoveryPending(format!(
            "deferred publication could not remove journal {} ({e}); recovery pending",
            journal_path.display()
        ))
    })
}

/// Returns true when the rollback had to clear a first-time-installed database
/// in place instead of unlinking it, which requires a follow-up full sync.
fn undo_video_swap(journal: &PublicationJournal) -> Result<bool> {
    if journal.target_existed {
        if journal.backup_created {
            restore_from_backup(&journal.backup, &journal.target_video)?;
        }
        Ok(false)
    } else {
        // Always call the removal helper so an absent target still gets a
        // durable parent-directory sync before the journal is cleared.
        match remove_database_file(&journal.target_video) {
            Ok(()) => Ok(false),
            Err(JellyError::Deferred(_)) => {
                MapDb::set_meta_durable(&journal.target_map, "needs_full_sync", "1")?;
                schema::clear_video_database_rows(&journal.target_video)?;
                warn!(
                    target = %journal.target_video.display(),
                    "first-time database cannot be unlinked while Kodi runs; cleared media rows in place"
                );
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }
}

/// Recover a publication that was interrupted after staging or installing the
/// replacement video database. Journal read, validation and actions all run
/// under a publication lock derived from the map path, before serving IPC.
/// Returns true when a follow-up full sync is required.
pub fn recover_unfinished_publication(cfg: &Config) -> Result<bool> {
    let journal_path = publication_journal_path(&cfg.map_db_path);
    let _publication_lock = acquire_swap_lock(&publication_lock_path(&cfg.map_db_path))?;
    let raw = match std::fs::read_to_string(&journal_path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Confirm a prior journal removal is durable before resuming deltas.
            sync_parent_dir(&journal_path)?;
            let needs_full_sync = MapDb::get_meta_strict(&cfg.map_db_path, "needs_full_sync")?
                .as_deref()
                == Some("1");
            return Ok(needs_full_sync);
        }
        Err(e) => return Err(e.into()),
    };
    let mut journal: PublicationJournal = serde_json::from_str(&raw)?;
    if journal.target_map != cfg.map_db_path {
        return Err(JellyError::Other(format!(
            "publication journal target map {} does not match configured {}",
            journal.target_map.display(),
            cfg.map_db_path.display()
        )));
    }
    let lock_path = journal.target_video.with_extension("db.jellykodi.lock");
    let _swap_lock = acquire_swap_lock(&lock_path)?;
    let map_live = MapDb::get_meta_strict(&cfg.map_db_path, "publication_id")?
        .as_deref()
        == Some(journal.publication_id.as_str());
    let mut resync_required = MapDb::get_meta_strict(&cfg.map_db_path, "needs_full_sync")?
        .as_deref()
        == Some("1");
    match journal.phase {
        PublicationPhase::Prepared | PublicationPhase::Rollback => {
            warn!("recovering interrupted/rolled-back library publication");
            resync_required |= undo_video_swap(&journal)?;
            cleanup_publication_staging(&journal);
            remove_publication_journal_checked(&journal_path)?;
        }
        PublicationPhase::VideoInstalled => {
            if map_live {
                info!(publication_id = %journal.publication_id, "library publication already completed; clearing journal");
                cleanup_publication_staging(&journal);
                remove_publication_journal_checked(&journal_path)?;
            } else if journal.staging_map.try_exists()? {
                match publish_staged_file(&journal.staging_map, &cfg.map_db_path) {
                    Ok(()) => {
                        info!(publication_id = %journal.publication_id, "completed interrupted map publication");
                        cleanup_publication_staging(&journal);
                        remove_publication_journal_checked(&journal_path)?;
                    }
                    Err(e) => {
                        warn!("interrupted map publication failed ({e}); rolling back video database");
                        begin_rollback(&journal_path, &mut journal)?;
                        resync_required |= undo_video_swap(&journal)?;
                        cleanup_publication_staging(&journal);
                        remove_publication_journal_checked(&journal_path)?;
                    }
                }
            } else {
                warn!("interrupted map publication has no staged map; rolling back video database");
                if let Err(e) = begin_rollback(&journal_path, &mut journal) {
                    warn!("failed to record rollback phase ({e}); continuing rollback");
                }
                resync_required |= undo_video_swap(&journal)?;
                cleanup_publication_staging(&journal);
                remove_publication_journal_checked(&journal_path)?;
            }
        }
    }
    Ok(resync_required)
}

#[cfg(test)]
static IPC_FENCE_CHECKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

async fn check_ipc_fence(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
) -> bool {
    let cleared = try_clear_ipc_fence(client, cfg, state).await;
    #[cfg(test)]
    IPC_FENCE_CHECKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    cleared
}

async fn try_clear_ipc_fence(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
) -> bool {
    match resolve_library_identity_check(client, cfg, state).await {
        IdentityCheck::Ready => {
            if sync_client_identity_from_map(client, cfg, state).await {
                clear_transition_fence(client, state).await;
                if untagged_playback_blocked(cfg) {
                    state.set_reject_untagged_playback(true);
                }
                true
            } else {
                false
            }
        }
        IdentityCheck::Rebuild(_) => {
            warn!("library identity changed; full sync required before clearing ipc-only fence");
            false
        }
        IdentityCheck::Unresolved => {
            warn!("library identity unresolved in ipc-only mode; keeping fence");
            false
        }
    }
}

async fn recover_unfinished_publication_async(cfg: &Config) -> Result<bool> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || recover_unfinished_publication(&cfg))
        .await
        .map_err(|e| JellyError::Other(format!("publication recovery join: {e}")))?
}

/// Maintenance loop for `--ipc-only`: recover unfinished publications and clear
/// the identity fence only when the library identity verifies.
pub async fn run_ipc_maintenance(client: JellyfinClient, cfg: Config, state: Arc<AppState>) {
    let mut tick = tokio::time::interval(tokio::time::Duration::from_secs(3));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut recovery_resync_waiting = false;
    let mut config_rebuild_pending = cfg.pending_library_rebuild;
    loop {
        let shutdown = state.shutdown_notify.notified();
        tokio::pin!(shutdown);
        if state.is_shutting_down() {
            break;
        }
        tokio::select! {
            _ = &mut shutdown => break,
            _ = tick.tick() => {}
        }
        if state.is_shutting_down() {
            break;
        }
        if state.is_playing() {
            continue;
        }
        let needs_full_sync = MapDb::get_meta_strict(&cfg.map_db_path, "needs_full_sync")
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        if state.publication_recovery_pending()
            || publication_journal_path(&cfg.map_db_path)
                .try_exists()
                .unwrap_or(true)
            || needs_full_sync
        {
            let cfg_recover = cfg.clone();
            match tokio::task::spawn_blocking(move || {
                recover_unfinished_publication(&cfg_recover)
            })
            .await
            {
                Ok(Ok(resync_needed)) => {
                    state.set_publication_recovery_pending(false);
                    if resync_needed {
                        recovery_resync_waiting = true;
                        state.set_library_transition_pending(true);
                        state.request_resync();
                    }
                }
                Ok(Err(e)) => {
                    state.set_publication_recovery_pending(true);
                    state.set_library_transition_pending(true);
                    warn!("ipc-only publication recovery deferred: {e}");
                    continue;
                }
                Err(e) => {
                    state.set_publication_recovery_pending(true);
                    state.set_library_transition_pending(true);
                    warn!("ipc-only publication recovery join failed: {e}");
                    continue;
                }
            }
        }
        if state.has_pending_resync() && !state.is_playing() {
            state.take_pending_resync();
            let active_token = take_force_rebuild_marker(&cfg).await;
            let rebuild = config_rebuild_pending || active_token.is_some();
            match full_sync_with_options(
                &client,
                &cfg,
                &state,
                rebuild,
                rebuild,
                None,
            )
            .await
            {
                Ok(()) => {
                    recovery_resync_waiting = false;
                    let finish = finish_rebuild_markers(&cfg, active_token.as_deref()).await;
                    let followup = match finish {
                        Some(again) => {
                            config_rebuild_pending = false;
                            again
                        }
                        None => true,
                    };
                    if followup {
                        state.set_library_transition_pending(true);
                        state.request_resync();
                        continue;
                    }
                    if check_ipc_fence(&client, &cfg, &state).await {
                        info!(
                            "recovery full sync completed in ipc-only mode; transition fence cleared"
                        );
                    } else {
                        state.set_library_transition_pending(true);
                    }
                }
                Err(e) => {
                    warn!("ipc-only recovery full sync failed: {e}");
                    state.set_last_error(e.to_string()).await;
                    let recovery_required = matches!(e, JellyError::RecoveryPending(_))
                        || publication_journal_path(&cfg.map_db_path)
                            .try_exists()
                            .unwrap_or(true)
                        || MapDb::get_meta_strict(&cfg.map_db_path, "needs_full_sync")
                            .ok()
                            .flatten()
                            .as_deref()
                            == Some("1");
                    if recovery_required {
                        state.set_publication_recovery_pending(true);
                        state.set_library_transition_pending(true);
                    } else if state.library_transition_pending()
                        || state.publication_recovery_pending()
                        || state.transition_identity_server_id().is_some()
                    {
                        state.set_library_transition_pending(true);
                    }
                    state.request_resync();
                }
            }
            continue;
        }
        if recovery_resync_waiting || !state.library_transition_pending() {
            continue;
        }
        if config_rebuild_pending || force_rebuild_marker_requested(&cfg) {
            continue;
        }
        if check_ipc_fence(&client, &cfg, &state).await {
            info!("library identity verified in ipc-only mode; transition fence cleared");
        }
    }
}

/// Publish the replacement video DB and map together with a durable journal so a
/// crash between the two writes can be completed or rolled back on startup. If
/// map publishing fails after the video DB was installed, restore the previous
/// video DB from the snapshot created by this swap (or remove the freshly
/// installed DB when the destination did not exist before).
fn mark_publication_recovery_required(state: &Arc<AppState>) {
    state.set_publication_recovery_pending(true);
    state.set_library_transition_pending(true);
}

#[cfg(test)]
fn commit_library_pair(
    publication_id: &str,
    staging_swap: &Path,
    target_swap: &Path,
    map_staging: &Path,
    map_path: &Path,
    identity_switch: bool,
    state: &Arc<AppState>,
) -> Result<bool> {
    commit_library_pair_with_rebase(
        publication_id,
        staging_swap,
        target_swap,
        map_staging,
        map_path,
        identity_switch,
        state,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn commit_library_pair_with_rebase(
    publication_id: &str,
    staging_swap: &Path,
    target_swap: &Path,
    map_staging: &Path,
    map_path: &Path,
    identity_switch: bool,
    state: &Arc<AppState>,
    rebase_local_userdata_since: Option<u64>,
) -> Result<bool> {
    let backup = swap_backup_path(target_swap, identity_switch);
    let journal_path = publication_journal_path(map_path);
    if journal_path.try_exists()? {
        mark_publication_recovery_required(state);
        return Err(JellyError::RecoveryPending(format!(
            "unfinished library publication journal {} must be recovered first",
            journal_path.display()
        )));
    }
    // Hold the map swap lock across the userdata rebase, video snapshot/swap,
    // and map publication so admitted stop writes cannot be lost or land in the
    // replacement databases.
    let _map_swap_lock = schema::acquire_map_swap_lock(map_path)?;
    let mut rebased_redirects: Vec<(String, String)> = Vec::new();
    let mut deferred_superseded: Vec<(String, u64)> = Vec::new();
    if let Some(since_epoch) = rebase_local_userdata_since {
        let dirty_ids = state.local_userdata_ids_to_rebase(since_epoch);
        if !dirty_ids.is_empty() {
            // Compare all local write epochs (including confirmed writes older
            // than since_epoch) that converge onto the same staged canonical ID
            // so an older unsent alias write can never overwrite a newer write.
            let all_epochs = state.all_local_userdata_write_epochs();
            let mut dirty_canons: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for id in &dirty_ids {
                let canon = schema::canonical_mapped_id(map_staging, id)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| id.clone());
                dirty_canons.insert(canon);
            }
            let mut by_canon: std::collections::HashMap<String, Vec<(u64, String)>> =
                std::collections::HashMap::new();
            for (id, ep) in all_epochs {
                let canon = schema::canonical_mapped_id(map_staging, &id)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| id.clone());
                if dirty_canons.contains(&canon) {
                    by_canon.entry(canon).or_default().push((ep, id));
                }
            }
            let mut winners: Vec<(u64, String)> = Vec::new();
            let mut superseded: Vec<(String, u64)> = Vec::new();
            for (canon, entries) in by_canon {
                // Prefer candidates that still resolve in the live library, then highest
                // epoch, then the canonical ID itself, so an unmapped alias with a tied
                // epoch can never cause rebase to skip the canonical item's playback.
                if let Some((win_ep, win_id)) = entries.iter().max_by(|a, b| {
                    let a_live = schema::canonical_mapped_id(map_path, &a.1)
                        .ok()
                        .flatten()
                        .is_some();
                    let b_live = schema::canonical_mapped_id(map_path, &b.1)
                        .ok()
                        .flatten()
                        .is_some();
                    a_live
                        .cmp(&b_live)
                        .then_with(|| a.0.cmp(&b.0))
                        .then_with(|| (a.1 == canon).cmp(&(b.1 == canon)))
                        .then_with(|| a.1.cmp(&b.1))
                }) {
                    let win_ep = *win_ep;
                    for (ep, id) in &entries {
                        if id != win_id && *ep < win_ep {
                            superseded.push((id.clone(), win_ep));
                        }
                    }
                    winners.push((win_ep, win_id.clone()));
                }
            }
            winners.sort();
            let winning_ids: Vec<String> = winners.into_iter().map(|(_, id)| id).collect();
            let rebased = schema::rebase_local_playback_state(
                target_swap,
                map_path,
                staging_swap,
                map_staging,
                &winning_ids,
            )?;
            if rebased > 0 {
                for id in &winning_ids {
                    if let Ok(Some(new_canon)) = schema::canonical_mapped_id(map_staging, id)
                        && new_canon != *id
                    {
                        rebased_redirects.push((id.clone(), new_canon));
                    }
                }
                deferred_superseded = superseded;
                info!(
                    rebased,
                    "rebased local playback writes onto staged library before format-upgrade swap"
                );
            }
        }
    }
    let target_existed = target_swap.try_exists()?;
    let backup_created = prepare_swap_backup(target_swap, &backup)?;
    if target_existed && !backup_created {
        return Err(JellyError::Other(
            "pre-swap recovery snapshot was not created".into(),
        ));
    }
    let mut journal = PublicationJournal {
        publication_id: publication_id.to_string(),
        phase: PublicationPhase::Prepared,
        target_video: target_swap.to_path_buf(),
        staging_video: staging_swap.to_path_buf(),
        target_map: map_path.to_path_buf(),
        staging_map: map_staging.to_path_buf(),
        backup,
        target_existed,
        backup_created,
    };
    if let Err(journal_err) = write_publication_journal(&journal_path, &journal) {
        if !matches!(journal_path.try_exists(), Ok(false)) {
            mark_publication_recovery_required(state);
            return Err(JellyError::RecoveryPending(format!(
                "publication journal could not be confirmed durable ({journal_err}); recovery pending"
            )));
        }
        return Err(journal_err);
    }
    let outcome = match swap_into_place_with_snapshot(
        staging_swap,
        target_swap,
        &journal.backup,
        backup_created,
    ) {
        Ok(outcome) => outcome,
        Err(e) => {
            if e.needs_restart() {
                state.needs_restart.store(true, Ordering::SeqCst);
            }
            let recovery_pending_error =
                matches!(&e, schema::SwapError::Refused(JellyError::RecoveryPending(_)));
            if !recovery_pending_error {
                // The live target was not modified, so no rollback journal
                // should remain to undo later delta writes.
                if let Err(abort_err) = abort_deferred_publication(&journal, &journal_path) {
                    if matches!(abort_err, JellyError::RecoveryPending(_)) {
                        mark_publication_recovery_required(state);
                    }
                    return Err(abort_err);
                }
            } else {
                mark_publication_recovery_required(state);
            }
            return Err(e.into());
        }
    };
    if !outcome.live_updated {
        state.needs_restart.store(true, Ordering::SeqCst);
    }
    journal.phase = PublicationPhase::VideoInstalled;
    journal.target_existed = outcome.target_existed;
    journal.backup_created = outcome.backup_created;
    if let Err(journal_err) = write_publication_journal(&journal_path, &journal) {
        return await_failed_rollback(
            &journal_path,
            &mut journal,
            &format!("journal update failed during publication ({journal_err})"),
            journal_err,
            state,
        );
    }
    if let Err(map_err) = schema::publish_staged_file_locked(map_staging, map_path) {
        if let Err(rb_err) = begin_rollback(&journal_path, &mut journal) {
            warn!(
                "map publish failed ({map_err}); rollback journal write failed ({rb_err}); recovery pending"
            );
            mark_publication_recovery_required(state);
            return Err(JellyError::RecoveryPending(format!(
                "map publish failed ({map_err}); rollback journal write failed ({rb_err})"
            )));
        }
        match undo_video_swap(&journal) {
            Ok(resync_required) => {
                if resync_required {
                    state.set_library_transition_pending(true);
                    state.request_resync();
                }
            }
            Err(restore_err) => {
                warn!(
                    "map publish failed after video swap ({map_err}); rollback deferred/failed ({restore_err}); recovery journal retained"
                );
                mark_publication_recovery_required(state);
                return Err(JellyError::RecoveryPending(format!(
                    "map publish failed after video swap ({map_err}); rollback deferred: {restore_err}"
                )));
            }
        }
        cleanup_publication_staging(&journal);
        if let Err(remove_err) = remove_publication_journal_checked(&journal_path) {
            warn!(
                "map publish failed after video swap ({map_err}); restored previous library but journal removal failed ({remove_err}); recovery pending"
            );
            mark_publication_recovery_required(state);
            return Err(JellyError::RecoveryPending(format!(
                "map publish failed after video swap ({map_err}); journal removal failed ({remove_err}); recovery pending"
            )));
        }
        if matches!(map_err, JellyError::Deferred(_)) {
            warn!("map publish deferred after video swap ({map_err}); restored previous library");
            return Err(map_err);
        }
        warn!("map publish failed after video swap ({map_err}); restored previous library");
        return Err(JellyError::Other(format!(
            "map publish failed after video swap: {map_err}"
        )));
    }
    // Both video and map DBs are now published; discard superseded markers
    // before transferring winners so transferring a winner's epoch onto the
    // canonical ID cannot prevent removal of a superseded canonical report.
    for (old_id, win_ep) in deferred_superseded {
        state.discard_superseded_unsent_local_userdata(&old_id, win_ep);
    }
    for (from_id, to_id) in rebased_redirects {
        state.transfer_unsent_local_userdata(&from_id, &to_id);
    }
    cleanup_publication_staging(&journal);
    if let Err(remove_err) = remove_publication_journal_checked(&journal_path) {
        warn!(
            "library publication completed but journal removal failed ({remove_err}); recovery pending"
        );
        mark_publication_recovery_required(state);
        return Err(JellyError::RecoveryPending(format!(
            "library publication completed but journal removal failed ({remove_err}); recovery pending"
        )));
    }
    Ok(outcome.live_updated)
}

fn await_failed_rollback(
    journal_path: &Path,
    journal: &mut PublicationJournal,
    context: &str,
    original_error: JellyError,
    state: &Arc<AppState>,
) -> Result<bool> {
    if let Err(rb_err) = begin_rollback(journal_path, journal) {
        warn!("{context}; rollback journal write failed ({rb_err}); recovery pending");
        mark_publication_recovery_required(state);
        return Err(JellyError::RecoveryPending(format!(
            "{context}; rollback journal write failed ({rb_err}); recovery pending: {original_error}"
        )));
    }
    match undo_video_swap(journal) {
        Ok(resync_required) => {
            if resync_required {
                state.set_library_transition_pending(true);
                state.request_resync();
            }
        }
        Err(restore_err) => {
            warn!("{context}; video rollback deferred/failed ({restore_err}); recovery pending");
            mark_publication_recovery_required(state);
            return Err(JellyError::RecoveryPending(format!(
                "{context}; video rollback deferred/failed ({restore_err}); recovery pending: {original_error}"
            )));
        }
    }
    cleanup_publication_staging(journal);
    if let Err(remove_err) = remove_publication_journal_checked(journal_path) {
        warn!(
            "{context}; restored previous library but journal removal failed ({remove_err}); recovery pending"
        );
        mark_publication_recovery_required(state);
        return Err(JellyError::RecoveryPending(format!(
            "{context}; restored previous library but journal removal failed ({remove_err}); recovery pending: {original_error}"
        )));
    }
    warn!("{context}; restored previous library");
    Err(original_error)
}

pub async fn run_sync_workers(client: JellyfinClient, cfg: Config, state: Arc<AppState>) {
    if state.is_shutting_down() {
        info!("sync worker shutting down");
        return;
    }
    let mut recovery_pending = false;
    let mut recovery_resync_required = false;
    match recover_unfinished_publication_async(&cfg).await {
        Ok(resync_required) => {
            state.set_publication_recovery_pending(false);
            recovery_resync_required = resync_required;
        }
        Err(e) => {
            state.set_publication_recovery_pending(true);
            warn!("unfinished library publication recovery deferred: {e}");
            recovery_pending = true;
            mark_untagged_playback_blocked(&cfg);
            state.set_library_transition_pending(true);
        }
    }
    if let Err(e) = widgets::refresh_widgets_now(&client, &state, WidgetScope::Full).await {
        warn!("initial widget refresh failed: {e}");
        if state.is_shutting_down() {
            info!("sync worker shutting down");
            return;
        }
        let err_gen = state.set_last_error(e.to_string()).await;
        // A cold cache on a slow server can exceed the interactive 25s budget.
        // Retry with the startup budget and clear only the error recorded by
        // this attempt, so unrelated or newer failures survive.
        let client = client.clone();
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if state.is_shutting_down() {
                return;
            }
            match widgets::refresh_widgets_prime(&client, &state, WidgetScope::Full).await {
                Ok(()) => state.clear_last_error_if_gen(err_gen).await,
                Err(e) => warn!("initial widget retry failed: {e}"),
            }
        });
    }
    if state.is_shutting_down() {
        info!("sync worker shutting down");
        return;
    }

    let map_empty = if !cfg.map_db_path.exists() {
        true
    } else {
        match MapDb::map_row_count(&cfg.map_db_path) {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) => {
                warn!("failed to read library map population: {e}");
                false
            }
        }
    };
    let mut skip_initial_delta = false;
    let mut force_identity_rebuild = false;
    let mut block_delta = false;
    let mut pending_identity: Option<LibraryIdentity> = None;
    let mut identity_unresolved = false;
    let mut busy_retry_pending = false;
    let mut transition_retry_at: Option<Instant> = None;
    let mut transition_retry_failures: u32 = 0;
    let mut active_rebuild_token: Option<String> = None;
    let mut format_upgrade = FormatUpgradeState::default();
    let mut recovery_resync_owed = false;
    let mut logged_initial_idle_check = false;
    let mut confirmed_rebuild = cfg.pending_library_rebuild
        || force_rebuild_marker_token(&cfg).ok().flatten().is_some();

    let mut force_rebuild_marker =
        cfg.pending_library_rebuild || force_rebuild_marker_requested(&cfg);
    if recovery_pending || recovery_resync_required {
        block_delta = true;
        skip_initial_delta = true;
    }
    if recovery_resync_required {
        mark_untagged_playback_blocked(&cfg);
        state.set_library_transition_pending(true);
        state.request_resync();
    }
    if map_empty && force_rebuild_marker {
        force_identity_rebuild = true;
        block_delta = true;
        skip_initial_delta = true;
        mark_untagged_playback_blocked(&cfg);
        state.set_library_transition_pending(true);
    }
    if !map_empty {
        if force_rebuild_marker {
            // Honor the durable rebuild intent even if the server probe is down;
            // the identity is resolved lazily by the rebuild itself.
            info!("library rebuild marker present; scheduling staged rebuild");
            force_identity_rebuild = true;
            block_delta = true;
            skip_initial_delta = true;
            mark_untagged_playback_blocked(&cfg);
            state.set_library_transition_pending(true);
        } else if recovery_pending {
            // Keep the transition fence until the unfinished publication is
            // recovered; identity is re-verified after recovery completes.
            info!("library publication recovery pending; deferring identity check");
        } else if recovery_resync_required {
            info!("recovery full sync required; deferring identity check");
        } else {
            match resolve_library_identity_check(&client, &cfg, &state).await {
                IdentityCheck::Ready => {
                    if sync_client_identity_from_map(&client, &cfg, &state).await {
                        clear_transition_fence(&client, &state).await;
                        if untagged_playback_blocked(&cfg) {
                            state.set_reject_untagged_playback(true);
                        }
                        if should_check_library_format_upgrade(
                            format_upgrade.checked,
                            map_empty,
                            force_rebuild_marker,
                            recovery_pending,
                            recovery_resync_required,
                            force_identity_rebuild,
                        ) {
                            format_upgrade
                                .mark_checked_result(evaluate_library_format_upgrade(&cfg));
                        }
                    } else {
                        warn!("library identity unavailable after verification; deferring");
                        identity_unresolved = true;
                        block_delta = true;
                        skip_initial_delta = true;
                        transition_retry_failures = 1;
                        transition_retry_at = Some(Instant::now() + retry_backoff_delay(1));
                        mark_untagged_playback_blocked(&cfg);
                        state.set_library_transition_pending(true);
                    }
                }
                IdentityCheck::Rebuild(identity) => {
                    info!("library identity changed; scheduling staged rebuild");
                    force_identity_rebuild = true;
                    confirmed_rebuild = false;
                    block_delta = true;
                    skip_initial_delta = true;
                    pending_identity = Some(identity);
                    mark_untagged_playback_blocked(&cfg);
                    state.set_library_transition_pending(true);
                }
                IdentityCheck::Unresolved => {
                    warn!("library identity unresolved at startup; deferring library writes");
                    identity_unresolved = true;
                    block_delta = true;
                    skip_initial_delta = true;
                    transition_retry_failures = 1;
                    transition_retry_at = Some(Instant::now() + retry_backoff_delay(1));
                    mark_untagged_playback_blocked(&cfg);
                    state.set_library_transition_pending(true);
                }
            }
        }
    }

    if map_empty {
        info!("map db empty — starting initial full sync");
        if state.is_playing() {
            // Defer to the idle gate so delta/poll keep running (same policy as manual resync).
            state.request_resync();
        } else {
            if let Some(token) = take_force_rebuild_marker(&cfg).await {
                active_rebuild_token = Some(token);
                confirmed_rebuild = true;
                force_identity_rebuild = true;
                block_delta = true;
                skip_initial_delta = true;
                state.set_library_transition_pending(true);
            }
            let force = force_identity_rebuild;
            match full_sync_with_options(
                &client,
                &cfg,
                &state,
                force,
                confirmed_rebuild,
                pending_identity.clone(),
            )
            .await
            {
                Ok(()) => {
                    let finish = finish_rebuild_markers(&cfg, active_rebuild_token.as_deref()).await;
                    active_rebuild_token = None;
                    let rebuild_again = match finish {
                        Some(again) => {
                            confirmed_rebuild = again;
                            again
                        }
                        None => {
                            confirmed_rebuild = false;
                            true
                        }
                    };
                    force_identity_rebuild = rebuild_again;
                    block_delta = false;
                    pending_identity = None;
                    busy_retry_pending = false;
                    force_rebuild_marker = rebuild_again;
                    if rebuild_again {
                        block_delta = true;
                        skip_initial_delta = true;
                        state.set_library_transition_pending(true);
                        state.request_resync();
                    } else if sync_client_identity_from_map(&client, &cfg, &state).await {
                        clear_transition_fence(&client, &state).await;
                        if !state.is_shutting_down() && state.take_delta_pending() {
                            state.delta_notify.notify_one();
                        }
                    } else {
                        warn!("published library identity unavailable after initial sync; deferring");
                        block_delta = true;
                        identity_unresolved = true;
                        transition_retry_failures = 1;
                        transition_retry_at = Some(Instant::now() + retry_backoff_delay(1));
                        state.set_library_transition_pending(true);
                    }
                }
                Err(JellyError::Cancelled) => {
                    info!("initial full sync cancelled");
                }
                Err(e) if matches!(e, JellyError::RecoveryPending(_)) => {
                    warn!("initial full sync deferred pending publication recovery: {e}");
                    state.set_last_error(e.to_string()).await;
                    recovery_pending = true;
                    block_delta = true;
                    state.set_library_transition_pending(true);
                    schedule_transition_retry(
                        &state,
                        &mut transition_retry_failures,
                        &mut transition_retry_at,
                    );
                }
                Err(e)
                    if force_rebuild_marker || is_recoverable_sync_error(&e) =>
                {
                    if matches!(e, JellyError::Deferred(_)) {
                        busy_retry_pending = true;
                    }
                    warn!("initial full sync deferred; will retry: {e}");
                    state.set_last_error(e.to_string()).await;
                    schedule_transition_retry(
                        &state,
                        &mut transition_retry_failures,
                        &mut transition_retry_at,
                    );
                }
                Err(e) => {
                    warn!("initial full sync failed: {e}");
                    state.set_last_error(e.to_string()).await;
                }
            }
        }
    } else if force_identity_rebuild {
        if state.is_playing() {
            state.request_resync();
        } else {
            if let Some(token) = take_force_rebuild_marker(&cfg).await {
                active_rebuild_token = Some(token);
                confirmed_rebuild = true;
            }
            match full_sync_with_options(
                &client,
                &cfg,
                &state,
                true,
                confirmed_rebuild,
                pending_identity.clone(),
            )
            .await
            {
                Ok(()) => {
                    let finish = finish_rebuild_markers(&cfg, active_rebuild_token.as_deref()).await;
                    active_rebuild_token = None;
                    let rebuild_again = match finish {
                        Some(again) => {
                            confirmed_rebuild = again;
                            again
                        }
                        None => {
                            confirmed_rebuild = false;
                            true
                        }
                    };
                    force_identity_rebuild = rebuild_again;
                    block_delta = false;
                    pending_identity = None;
                    busy_retry_pending = false;
                    force_rebuild_marker = rebuild_again;
                    transition_retry_at = None;
                    transition_retry_failures = 0;
                    if rebuild_again {
                        block_delta = true;
                        skip_initial_delta = true;
                        state.set_library_transition_pending(true);
                        state.request_resync();
                    } else if sync_client_identity_from_map(&client, &cfg, &state).await {
                        clear_transition_fence(&client, &state).await;
                    } else {
                        warn!("published library identity unavailable after rebuild; deferring");
                        block_delta = true;
                        identity_unresolved = true;
                        transition_retry_failures = 1;
                        transition_retry_at = Some(Instant::now() + retry_backoff_delay(1));
                        state.set_library_transition_pending(true);
                    }
                }
                Err(JellyError::Cancelled) => {
                    info!("identity rebuild cancelled");
                }
                Err(e) if matches!(e, JellyError::RecoveryPending(_)) => {
                    warn!("identity rebuild deferred pending publication recovery: {e}");
                    state.set_last_error(e.to_string()).await;
                    recovery_pending = true;
                    block_delta = true;
                    state.set_library_transition_pending(true);
                    schedule_transition_retry(
                        &state,
                        &mut transition_retry_failures,
                        &mut transition_retry_at,
                    );
                }
                Err(e)
                    if is_recoverable_sync_error(&e) =>
                {
                    if matches!(e, JellyError::Deferred(_)) {
                        busy_retry_pending = true;
                    }
                    warn!("identity rebuild deferred; will retry: {e}");
                    state.set_last_error(e.to_string()).await;
                    schedule_transition_retry(
                        &state,
                        &mut transition_retry_failures,
                        &mut transition_retry_at,
                    );
                }
                Err(e) => {
                    busy_retry_pending = false;
                    warn!("identity rebuild failed; keeping existing library: {e}");
                    state.set_last_error(e.to_string()).await;
                    if state.library_transition_pending() {
                        schedule_fenced_rebuild_retry(
                            &state,
                            &mut transition_retry_failures,
                            &mut transition_retry_at,
                            &e,
                        );
                    }
                }
            }
        }
    }
    if state.is_shutting_down() {
        info!("sync worker shutting down");
        return;
    }

    let mut last_delta = MapDb::get_meta(&cfg.map_db_path, "last_delta")
        .ok()
        .flatten()
        .or_else(|| {
            MapDb::get_meta(&cfg.map_db_path, "last_full_sync")
                .ok()
                .flatten()
        })
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    if !map_empty && !skip_initial_delta && !state.has_pending_resync() {
        if let Err(e) = ensure_sibling_map_backfilled(&client, &cfg.map_db_path).await {
            warn!("startup sibling_map backfill failed: {e}");
        }
        if state.is_shutting_down() {
            info!("sync worker shutting down");
            return;
        }
        let started = Utc::now();
        match delta_sync(&client, &cfg, &state, &last_delta).await {
            Ok(changes) => {
                last_delta = delta_checkpoint_at(started, state.tuning().kodisync_publish_delay_secs);
                let _ = MapDb::set_meta(&cfg.map_db_path, "last_delta", &last_delta);
                // Catch-up can apply userdata or library changes after the
                // initial Full rebuild; refresh widgets when it did.
                let library_changed = state.has_library_changed();
                if !state.is_shutting_down()
                    && let Some(scope) = catchup_refresh_scope(changes, library_changed)
                {
                    widgets::request_widget_refresh(&client, &state, scope).await;
                }
            }
            Err(e) => {
                warn!("startup delta sync failed: {e}");
                // KodiSync can be unavailable while widget endpoints are healthy;
                // the initial fetch may also have failed. Rebuild widgets without
                // advancing the checkpoint so the delta is retried later.
                if !state.is_shutting_down() {
                    widgets::request_widget_refresh(&client, &state, WidgetScope::Full).await;
                }
            }
        }
        if state.is_shutting_down() {
            info!("sync worker shutting down");
            return;
        }
    }
    // interval_at panics on a zero period; clamp so a misconfigured 0 cannot kill the task.
    let poll = tokio::time::Duration::from_secs(cfg.kodisync_poll_secs.max(1));
    // Short tick so a queued resync starts as soon as playback goes idle without
    // blocking the delta/poll branches while we wait.
    let mut idle_tick = tokio::time::interval(tokio::time::Duration::from_secs(3));
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Persistent interval, not a per-iteration sleep: the idle tick fires every 3s and
    // would otherwise keep resetting a `sleep(poll)` so the KodiSync poll never runs.
    let mut poll_tick = tokio::time::interval_at(tokio::time::Instant::now() + poll, poll);
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    if state.is_shutting_down() {
        info!("sync worker shutting down");
        return;
    }
    loop {
        let shutdown = state.shutdown_notify.notified();
        tokio::pin!(shutdown);
        if state.is_shutting_down() {
            info!("sync worker shutting down");
            break;
        }
        tokio::select! {
            _ = &mut shutdown => {
                info!("sync worker shutting down");
                break;
            }
            _ = idle_tick.tick() => {
                if state.is_shutting_down() {
                    info!("sync worker shutting down");
                    break;
                }
                let retry_ready =
                    transition_retry_at.is_none_or(|at| Instant::now() >= at);
                if !state.syncing.load(Ordering::Relaxed) {
                    let marker_token = force_rebuild_marker_token(&cfg);
                    if let Ok(Some(_)) = &marker_token {
                        confirmed_rebuild = true;
                    }
                    let marker_requested = match &marker_token {
                        Ok(Some(_)) => true,
                        Ok(None) => false,
                        Err(e) => {
                            warn!(
                                "force_rebuild marker read failed; keeping rebuild scheduled: {e}"
                            );
                            true
                        }
                    };
                    if !force_identity_rebuild && marker_requested {
                        info!("library rebuild request observed; scheduling staged rebuild");
                        force_identity_rebuild = true;
                        block_delta = true;
                        state.set_library_transition_pending(true);
                        state.request_resync();
                    }
                    if force_identity_rebuild {
                        identity_unresolved = false;
                    }
                    if recovery_pending {
                        if retry_ready && !state.is_playing() {
                            match recover_unfinished_publication_async(&cfg).await {
                                Ok(resync_needed) => {
                                    state.set_publication_recovery_pending(false);
                                    recovery_pending = false;
                                    transition_retry_at = None;
                                    transition_retry_failures = 0;
                                    if resync_needed
                                        && format_upgrade.pending
                                        && !map_empty
                                        && !force_identity_rebuild
                                        && !state.has_pending_resync()
                                    {
                                        // Let the format-upgrade branch perform the recovery
                                        // full sync so it publishes its success notice; track
                                        // the obligation independently in case upgrade retries cap.
                                        recovery_resync_owed = true;
                                    } else if resync_needed || map_empty || force_identity_rebuild {
                                        state.request_resync();
                                    } else {
                                        if format_upgrade.pending {
                                            match evaluate_library_format_upgrade(&cfg) {
                                                LibraryFormatAction::UpToDate => {
                                                    let items = MapDb::map_row_count(&cfg.map_db_path)
                                                        .unwrap_or(0);
                                                    let last_full_sync = MapDb::get_meta(
                                                        &cfg.map_db_path,
                                                        "last_full_sync",
                                                    )
                                                    .ok()
                                                    .flatten()
                                                    .unwrap_or_else(|| Utc::now().to_rfc3339());
                                                    format_upgrade.record_success();
                                                    state
                                                        .complete_full_sync(
                                                            items,
                                                            last_full_sync,
                                                            Some(schema::LIBRARY_FORMAT_VERSION),
                                                        )
                                                        .await;
                                                    state.clear_last_error().await;
                                                }
                                                LibraryFormatAction::UpgradeNeeded { .. } => {
                                                    // Publication rolled back; keep format_upgrade.pending
                                                    // so the upgrade branch resumes after identity check.
                                                }
                                                LibraryFormatAction::DowngradeDetected { .. }
                                                | LibraryFormatAction::InvalidOrUnreadable => {
                                                    clear_format_upgrade_silent(
                                                        &state,
                                                        &mut format_upgrade,
                                                    );
                                                }
                                            }
                                        }
                                        identity_unresolved = true;
                                    }
                                }
                                Err(e) => {
                                    state.set_publication_recovery_pending(true);
                                    warn!("unfinished library publication recovery deferred: {e}");
                                    schedule_retry_backoff(
                                        &mut transition_retry_failures,
                                        &mut transition_retry_at,
                                    );
                                }
                            }
                        }
                    } else if identity_unresolved && retry_ready {
                        match resolve_library_identity_check(&client, &cfg, &state).await {
                            IdentityCheck::Ready => {
                                if sync_client_identity_from_map(&client, &cfg, &state).await {
                                    identity_unresolved = false;
                                    block_delta = false;
                                    transition_retry_at = None;
                                    transition_retry_failures = 0;
                                    clear_transition_fence(&client, &state).await;
                                    if should_check_library_format_upgrade(
                                        format_upgrade.checked,
                                        map_empty,
                                        force_rebuild_marker,
                                        recovery_pending,
                                        recovery_resync_required,
                                        force_identity_rebuild,
                                    ) {
                                        format_upgrade.mark_checked_result(
                                            evaluate_library_format_upgrade(&cfg),
                                        );
                                    }
                                    info!("library identity verified; resuming delta sync");
                                    state.delta_notify.notify_one();
                                } else {
                                    warn!("library identity unavailable after verification; deferring");
                                    schedule_retry_backoff(
                                        &mut transition_retry_failures,
                                        &mut transition_retry_at,
                                    );
                                }
                            }
                            IdentityCheck::Rebuild(identity) => {
                                info!("library identity changed; scheduling staged rebuild");
                                identity_unresolved = false;
                                force_identity_rebuild = true;
                                confirmed_rebuild = false;
                                pending_identity = Some(identity);
                                block_delta = true;
                                transition_retry_at = None;
                                state.set_library_transition_pending(true);
                                state.request_resync();
                            }
                            IdentityCheck::Unresolved => {
                                schedule_retry_backoff(
                                    &mut transition_retry_failures,
                                    &mut transition_retry_at,
                                );
                            }
                        }
                    } else if !state.is_playing()
                        && state.has_pending_resync()
                        && retry_ready
                    {
                        let mut proceed = true;
                        if busy_retry_pending {
                            if let Err(e) = recover_unfinished_publication_async(&cfg).await {
                                state.set_publication_recovery_pending(true);
                                warn!("unfinished library publication recovery deferred: {e}");
                                recovery_pending = true;
                                block_delta = true;
                                state.set_library_transition_pending(true);
                                schedule_transition_retry(
                                    &state,
                                    &mut transition_retry_failures,
                                    &mut transition_retry_at,
                                );
                                proceed = false;
                            } else {
                                state.set_publication_recovery_pending(false);
                                let blocked = find_or_create_myvideos_path(&cfg.kodi_db_dir)
                                    .ok()
                                    .and_then(|p| schema::database_write_busy_reason(&p));
                                if let Some(reason) = blocked {
                                    warn!("full sync publication still deferred: {reason}");
                                    state.set_last_error(reason).await;
                                    schedule_transition_retry(
                                        &state,
                                        &mut transition_retry_failures,
                                        &mut transition_retry_at,
                                    );
                                    proceed = false;
                                } else {
                                    busy_retry_pending = false;
                                }
                            }
                        }
                        if proceed {
                            state.take_pending_resync();
                            if let Some(token) = take_force_rebuild_marker(&cfg).await {
                                active_rebuild_token = Some(token);
                                confirmed_rebuild = true;
                                force_identity_rebuild = true;
                                block_delta = true;
                                state.set_library_transition_pending(true);
                            }
                            let force = force_identity_rebuild;
                            let identity = pending_identity.clone();
                            let sync_result = full_sync_with_options(
                                &client,
                                &cfg,
                                &state,
                                force,
                                confirmed_rebuild,
                                identity,
                            )
                            .await;
                            if state.transition_identity_server_id().is_some()
                                && state.library_transition_pending()
                            {
                                block_delta = true;
                                force_identity_rebuild = true;
                            }
                            match sync_result {
                                Ok(()) => {
                                    clear_format_upgrade_silent(&state, &mut format_upgrade);
                                    recovery_resync_owed = false;
                                    let finish = finish_rebuild_markers(
                                        &cfg,
                                        active_rebuild_token.as_deref(),
                                    )
                                    .await;
                                    active_rebuild_token = None;
                                    let rebuild_again = match finish {
                                        Some(again) => {
                                            confirmed_rebuild = again;
                                            again
                                        }
                                        None => {
                                            confirmed_rebuild = false;
                                            true
                                        }
                                    };
                                    force_identity_rebuild = rebuild_again;
                                    block_delta = false;
                                    pending_identity = None;
                                    busy_retry_pending = false;
                                    force_rebuild_marker = rebuild_again;
                                    last_delta = MapDb::get_meta(&cfg.map_db_path, "last_delta")
                                        .ok()
                                        .flatten()
                                        .unwrap_or_else(|| Utc::now().to_rfc3339());
                                    if rebuild_again {
                                        block_delta = true;
                                        state.set_library_transition_pending(true);
                                        state.request_resync();
                                    } else if sync_client_identity_from_map(&client, &cfg, &state).await {
                                        clear_transition_fence(&client, &state).await;
                                        transition_retry_at = None;
                                        transition_retry_failures = 0;
                                        if state.take_delta_pending() {
                                            state.delta_notify.notify_one();
                                        }
                                    } else {
                                        warn!("published library identity unavailable after sync; deferring");
                                        block_delta = true;
                                        identity_unresolved = true;
                                        transition_retry_failures = 1;
                                        transition_retry_at = Some(
                                            Instant::now() + retry_backoff_delay(1),
                                        );
                                        state.set_library_transition_pending(true);
                                    }
                                }
                                Err(JellyError::Cancelled) => {
                                    info!("full resync cancelled");
                                }
                                Err(e) if matches!(e, JellyError::RecoveryPending(_)) => {
                                    warn!("full sync deferred pending publication recovery: {e}");
                                    state.set_last_error(e.to_string()).await;
                                    recovery_pending = true;
                                    block_delta = true;
                                    state.set_library_transition_pending(true);
                                    schedule_transition_retry(
                                        &state,
                                        &mut transition_retry_failures,
                                        &mut transition_retry_at,
                                    );
                                }
                                Err(e) if matches!(e, JellyError::Deferred(_)) => {
                                    warn!("full sync publication deferred: {e}");
                                    state.set_last_error(e.to_string()).await;
                                    busy_retry_pending = true;
                                    schedule_transition_retry(
                                        &state,
                                        &mut transition_retry_failures,
                                        &mut transition_retry_at,
                                    );
                                }
                                Err(e)
                                    if is_sqlite_busy_error(&e)
                                        || ((force || block_delta)
                                            && (force_rebuild_marker
                                                || is_recoverable_sync_error(&e))) =>
                                {
                                    if matches!(e, JellyError::Deferred(_)) {
                                        busy_retry_pending = true;
                                    }
                                    warn!("full sync deferred; will retry: {e}");
                                    state.set_last_error(e.to_string()).await;
                                    schedule_transition_retry(
                                        &state,
                                        &mut transition_retry_failures,
                                        &mut transition_retry_at,
                                    );
                                }
                                Err(JellyError::Offline) => {
                                    // Keep it queued and retry once Jellyfin is reachable again.
                                    info!("full resync deferred: jellyfin offline");
                                    state.request_resync();
                                }
                                Err(e) => {
                                    busy_retry_pending = false;
                                    warn!("manual full sync failed: {e}");
                                    state.set_last_error(e.to_string()).await;
                                    if state.library_transition_pending() {
                                        schedule_fenced_rebuild_retry(
                                            &state,
                                            &mut transition_retry_failures,
                                            &mut transition_retry_at,
                                            &e,
                                        );
                                    }
                                }
                            }
                            if state.is_shutting_down() {
                                info!("sync worker shutting down");
                                break;
                            }
                        }
                    } else if format_upgrade.pending
                        && !state.is_playing()
                        && !state.has_pending_resync()
                        && retry_ready
                        && !recovery_pending
                        && !identity_unresolved
                        && !force_identity_rebuild
                    {
                        let mut proceed = true;
                        if busy_retry_pending {
                            if let Err(e) = recover_unfinished_publication_async(&cfg).await {
                                state.set_publication_recovery_pending(true);
                                warn!("unfinished library publication recovery deferred: {e}");
                                schedule_format_upgrade_recovery_retry(
                                    &state,
                                    &mut recovery_pending,
                                    &mut block_delta,
                                    &mut transition_retry_failures,
                                    &mut transition_retry_at,
                                );
                                proceed = false;
                            } else {
                                state.set_publication_recovery_pending(false);
                                let blocked = find_or_create_myvideos_path(&cfg.kodi_db_dir)
                                    .ok()
                                    .and_then(|p| schema::database_write_busy_reason(&p));
                                if let Some(reason) = blocked {
                                    warn!("library format upgrade publication still deferred: {reason}");
                                    state.set_last_error(reason).await;
                                    schedule_retry_backoff(
                                        &mut transition_retry_failures,
                                        &mut transition_retry_at,
                                    );
                                    proceed = false;
                                } else {
                                    busy_retry_pending = false;
                                }
                            }
                        }
                        if proceed {
                            state.set_library_upgrade_pending(true);
                            let sync_result = full_sync_for_format_upgrade(
                                &client,
                                &cfg,
                                &state,
                                schema::LIBRARY_FORMAT_VERSION,
                            )
                            .await;
                            let identity_transition = state.transition_identity_server_id().is_some()
                                && state.library_transition_pending();
                            if identity_transition {
                                block_delta = true;
                                force_identity_rebuild = true;
                            }
                            match sync_result {
                                Ok(()) => {
                                    // The upgrade notice was published atomically inside
                                    // `full_sync_inner` via `complete_full_sync` before
                                    // post-sync widget refresh.
                                    format_upgrade.record_success();
                                    recovery_resync_owed = false;
                                    busy_retry_pending = false;
                                    last_delta = MapDb::get_meta(&cfg.map_db_path, "last_delta")
                                        .ok()
                                        .flatten()
                                        .unwrap_or_else(|| Utc::now().to_rfc3339());
                                    if identity_transition {
                                        if sync_client_identity_from_map(&client, &cfg, &state).await
                                        {
                                            clear_transition_fence(&client, &state).await;
                                            block_delta = false;
                                            force_identity_rebuild = false;
                                            transition_retry_at = None;
                                            transition_retry_failures = 0;
                                            if state.take_delta_pending() {
                                                state.delta_notify.notify_one();
                                            }
                                        } else {
                                            warn!(
                                                "published library identity unavailable after format upgrade; deferring"
                                            );
                                            // The upgrade publication already landed; clear force_identity_rebuild
                                            // so the next idle tick keeps `identity_unresolved` and retries identity
                                            // verification instead of discarding it.
                                            force_identity_rebuild = false;
                                            identity_unresolved = true;
                                            transition_retry_failures = 1;
                                            transition_retry_at =
                                                Some(Instant::now() + retry_backoff_delay(1));
                                            state.set_library_transition_pending(true);
                                        }
                                    } else if sync_client_identity_from_map(&client, &cfg, &state)
                                        .await
                                    {
                                        clear_transition_fence(&client, &state).await;
                                        block_delta = false;
                                        transition_retry_at = None;
                                        transition_retry_failures = 0;
                                        if state.take_delta_pending() {
                                            state.delta_notify.notify_one();
                                        }
                                    } else {
                                        warn!(
                                            "published library identity unavailable after format upgrade; deferring"
                                        );
                                        block_delta = true;
                                        identity_unresolved = true;
                                        transition_retry_failures = 1;
                                        transition_retry_at =
                                            Some(Instant::now() + retry_backoff_delay(1));
                                        state.set_library_transition_pending(true);
                                    }
                                    state.set_library_upgrade_pending(format_upgrade.pending);
                                }
                                Err(e) => match format_upgrade.record_error(&e) {
                                    FormatUpgradeErrorOutcome::Cancelled => {
                                        info!("library format upgrade refresh cancelled");
                                        state.set_library_upgrade_pending(format_upgrade.pending);
                                    }
                                    FormatUpgradeErrorOutcome::RecoveryPending => {
                                        warn!(
                                            "library format upgrade refresh deferred pending publication recovery: {e}"
                                        );
                                        state.set_last_error(e.to_string()).await;
                                        schedule_format_upgrade_recovery_retry(
                                            &state,
                                            &mut recovery_pending,
                                            &mut block_delta,
                                            &mut transition_retry_failures,
                                            &mut transition_retry_at,
                                        );
                                    }
                                    FormatUpgradeErrorOutcome::Deferred => {
                                        warn!(
                                            "library format upgrade refresh publication deferred: {e}"
                                        );
                                        state.set_last_error(e.to_string()).await;
                                        busy_retry_pending = true;
                                        if identity_transition {
                                            schedule_transition_retry(
                                                &state,
                                                &mut transition_retry_failures,
                                                &mut transition_retry_at,
                                            );
                                        } else {
                                            schedule_retry_backoff(
                                                &mut transition_retry_failures,
                                                &mut transition_retry_at,
                                            );
                                        }
                                    }
                                    FormatUpgradeErrorOutcome::Transient => {
                                        warn!(
                                            "library format upgrade refresh deferred; will retry: {e}"
                                        );
                                        state.set_last_error(e.to_string()).await;
                                        if identity_transition {
                                            schedule_transition_retry(
                                                &state,
                                                &mut transition_retry_failures,
                                                &mut transition_retry_at,
                                            );
                                        } else {
                                            schedule_retry_backoff(
                                                &mut transition_retry_failures,
                                                &mut transition_retry_at,
                                            );
                                        }
                                    }
                                    FormatUpgradeErrorOutcome::HardRetry { attempts, delay } => {
                                        warn!(
                                            "library format upgrade refresh failed (attempt {attempts}/{LIBRARY_FORMAT_UPGRADE_MAX_FAILURES}); will retry: {e}"
                                        );
                                        state.set_last_error(e.to_string()).await;
                                        if identity_transition {
                                            schedule_fenced_rebuild_retry(
                                                &state,
                                                &mut transition_retry_failures,
                                                &mut transition_retry_at,
                                                &e,
                                            );
                                        } else {
                                            transition_retry_at = Some(Instant::now() + delay);
                                        }
                                    }
                                    FormatUpgradeErrorOutcome::Capped { attempts } => {
                                        warn!(
                                            "library format upgrade refresh failed after {attempts} attempts; stopping automatic retries: {e}"
                                        );
                                        state.set_last_error(e.to_string()).await;
                                        if identity_transition || recovery_resync_owed {
                                            if recovery_resync_owed {
                                                block_delta = true;
                                                state.set_library_transition_pending(true);
                                            }
                                            schedule_fenced_rebuild_retry(
                                                &state,
                                                &mut transition_retry_failures,
                                                &mut transition_retry_at,
                                                &e,
                                            );
                                        } else {
                                            transition_retry_at = None;
                                            transition_retry_failures = 0;
                                        }
                                        state
                                            .record_library_upgrade_notice(
                                                LibraryUpgradeNotice::Failed {
                                                    version: schema::LIBRARY_FORMAT_VERSION,
                                                    attempts,
                                                    reason: e.to_string(),
                                                },
                                            )
                                            .await;
                                    }
                                },
                            }
                            if state.is_shutting_down() {
                                info!("sync worker shutting down");
                                break;
                            }
                        }
                    }
                    if !logged_initial_idle_check
                        && format_upgrade.checked
                        && !state.is_playing()
                        && !state.has_pending_resync()
                        && retry_ready
                        && !recovery_pending
                        && !identity_unresolved
                        && !force_identity_rebuild
                    {
                        logged_initial_idle_check = true;
                        info!("sync worker completed initial idle check");
                    }
                }
            }
            _ = state.delta_notify.notified() => {
                if state.is_shutting_down() {
                    info!("sync worker shutting down");
                    break;
                }
                if block_delta {
                    continue;
                }
                if state.syncing.load(Ordering::Relaxed) {
                    state.mark_delta_pending();
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                    continue;
                }
                state.take_delta_pending();
                if let Err(e) = ensure_sibling_map_backfilled(&client, &cfg.map_db_path).await {
                    warn!("delta sibling_map backfill failed: {e}");
                }
                if state.is_shutting_down() {
                    info!("sync worker shutting down");
                    break;
                }
                let started = Utc::now();
                let scope = match delta_sync(&client, &cfg, &state, &last_delta).await {
                    Ok(changes) => {
                        last_delta = delta_checkpoint_at(started, state.tuning().kodisync_publish_delay_secs);
                        let _ = MapDb::set_meta(&cfg.map_db_path, "last_delta", &last_delta);
                        delta_refresh_scope(changes.structural, state.has_library_changed())
                    }
                    Err(e) => {
                        warn!("delta sync failed: {e}");
                        // KodiSync can fail while widget endpoints are healthy;
                        // an outstanding library change still needs a Full rebuild.
                        if state.has_library_changed() {
                            WidgetScope::Full
                        } else {
                            WidgetScope::UserData
                        }
                    }
                };
                if state.is_shutting_down() {
                    info!("sync worker shutting down");
                    break;
                }
                if state.take_delta_pending() {
                    state.delta_notify.notify_one();
                }
                widgets::request_widget_refresh(&client, &state, scope).await;
            }
            _ = poll_tick.tick() => {
                if state.is_shutting_down() {
                    info!("sync worker shutting down");
                    break;
                }
                if block_delta {
                    continue;
                }
                if state.syncing.load(Ordering::Relaxed) {
                    continue;
                }
                state.take_delta_pending();
                if let Err(e) = ensure_sibling_map_backfilled(&client, &cfg.map_db_path).await {
                    warn!("poll sibling_map backfill failed: {e}");
                }
                if state.is_shutting_down() {
                    info!("sync worker shutting down");
                    break;
                }
                let started = Utc::now();
                let scope = match delta_sync(&client, &cfg, &state, &last_delta).await {
                    Ok(_) => {
                        last_delta = delta_checkpoint_at(started, state.tuning().kodisync_publish_delay_secs);
                        let _ = MapDb::set_meta(&cfg.map_db_path, "last_delta", &last_delta);
                        WidgetScope::Full
                    }
                    Err(e) => {
                        warn!("kodisync poll failed: {e}");
                        // The periodic poll is the catch-up Full refresh even
                        // when KodiSync itself is unavailable.
                        WidgetScope::Full
                    }
                };
                if state.is_shutting_down() {
                    info!("sync worker shutting down");
                    break;
                }
                if state.take_delta_pending() {
                    state.delta_notify.notify_one();
                }
                widgets::request_widget_refresh(&client, &state, scope).await;
            }
        }
    }
}

pub async fn full_sync(client: &JellyfinClient, cfg: &Config, state: &Arc<AppState>) -> Result<()> {
    full_sync_with_options(client, cfg, state, false, false, None).await
}

async fn full_sync_with_options(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
    force_rebuild: bool,
    confirmed_rebuild: bool,
    identity: Option<LibraryIdentity>,
) -> Result<()> {
    if state.is_shutting_down() {
        return Err(JellyError::Cancelled);
    }
    state.clear_cancel();
    let _guard = state.begin_sync();
    let result = full_sync_inner(
        client,
        cfg,
        state,
        force_rebuild,
        confirmed_rebuild,
        identity,
        None,
    )
    .await;
    state.clear_sync_progress();
    result
}

async fn full_sync_for_format_upgrade(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
    format_upgrade_version: u32,
) -> Result<()> {
    if state.is_shutting_down() {
        return Err(JellyError::Cancelled);
    }
    state.clear_cancel();
    let _guard = state.begin_sync();
    let result = full_sync_inner(
        client,
        cfg,
        state,
        false,
        false,
        None,
        Some(format_upgrade_version),
    )
    .await;
    state.clear_sync_progress();
    result
}

async fn full_sync_inner(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
    force_rebuild: bool,
    confirmed_rebuild: bool,
    identity: Option<LibraryIdentity>,
    format_upgrade_version: Option<u32>,
) -> Result<()> {
    info!("full sync starting (ordered passes + fetch/db pipeline)");
    let journal_path = publication_journal_path(&cfg.map_db_path);
    if journal_path.try_exists()? {
        mark_publication_recovery_required(state);
        return Err(JellyError::RecoveryPending(format!(
            "unfinished library publication journal {} must be recovered first",
            journal_path.display()
        )));
    }
    // Probe reachability regardless of the cached websocket flag, which can be stale. A
    // failed probe returns Offline before staging is touched so the caller re-queues.
    match client.ping().await {
        Ok(()) => state.set_online(true),
        Err(JellyError::Offline) => return Err(JellyError::Offline),
        Err(e) => {
            // Reachable but ping failed for another reason (e.g. auth); let the sync
            // surface the real error instead of masking it as offline.
            warn!("jellyfin preflight ping failed: {e}");
        }
    }
    let probed_identity = match client.public_server_info().await {
        Ok(info) if !info.id.is_empty() => Some(LibraryIdentity {
            server_id: info.id,
            user_id: cfg.user_id.clone(),
            server_url: cfg.server_url.clone(),
        }),
        Ok(_) | Err(_) => None,
    };
    let library_identity = probed_identity.or(identity).or_else(|| {
        cfg.server_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|server_id| LibraryIdentity {
                server_id: server_id.to_string(),
                user_id: cfg.user_id.clone(),
                server_url: cfg.server_url.clone(),
            })
    });
    if force_rebuild && library_identity.is_none() {
        return Err(JellyError::Offline);
    }
    let mut identity_switch = force_rebuild;
    if let Some(stored) = MapDb::library_identity(&cfg.map_db_path).ok().flatten()
        && let Some(probed) = library_identity.as_ref()
        && (stored.server_id != probed.server_id
            || normalize_user_id(&stored.user_id) != normalize_user_id(&probed.user_id))
    {
        identity_switch = true;
        mark_untagged_playback_blocked(cfg);
        state.set_transition_identity_server_id(Some(probed.server_id.clone()));
        state.set_library_transition_pending(true);
    }
    // Capture delta boundary and userdata epoch before any full-sync fetches (with 5s overlap for whole-second timestamps).
    let sync_boundary = (Utc::now() - chrono::Duration::seconds(5)).to_rfc3339();
    let userdata_epoch_before = state.userdata_epoch();
    std::fs::create_dir_all(&cfg.staging_dir)?;
    std::fs::create_dir_all(&cfg.kodi_db_dir)?;

    // Derive the staging name from the live DB version (149/150/…) instead of a fixed one.
    let target = find_or_fallback_myvideos_path(&cfg.kodi_db_dir)?;
    let target_stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("MyVideos149");
    reclaim_abandoned_staging_files(&cfg.staging_dir, target_stem);
    let staging = staging_db_path(&cfg.staging_dir, target_stem);
    // Declared before `conn` so the connection closes before the file is removed on exit.
    let staging_cleanup = StagingCleanup::create(staging.clone())?;
    let (conn, _caps) = open_staging_db(&staging, target.exists().then_some(target.as_path()))?;
    let cache = FkCache::init(&conn)?;

    let concurrency = if state.is_playing() {
        cfg.sync_concurrency_playing
    } else {
        cfg.sync_concurrency
    };

    // Pass 1: library roots with full People/Studios/Genres and MediaSources.
    let (conn, cache, n1, sources_ok) = sync_pass(SyncPass {
        client,
        cfg,
        state,
        concurrency,
        include_types: "Movie,Series,BoxSet",
        fields: SYNC_FIELDS_ROOTS,
        cast_limit: cfg.cast_limit,
        pass_name: "roots",
        conn,
        cache,
    })
    .await?;
    let mut sibling_sources_complete = sources_ok;
    // Pass 2: seasons (lean fields) — cache.shows populated from pass 1.
    let (conn, cache, n2, sources_ok) = sync_pass(SyncPass {
        client,
        cfg,
        state,
        concurrency,
        include_types: "Season",
        fields: SYNC_FIELDS_LEAN,
        cast_limit: 0,
        pass_name: "seasons",
        conn,
        cache,
    })
    .await?;
    sibling_sources_complete &= sources_ok;
    // Pass 3: episodes with the same fields and cast budget as movies.
    let (mut conn, cache, n3, sources_ok) = sync_pass(SyncPass {
        client,
        cfg,
        state,
        concurrency,
        include_types: "Episode",
        fields: SYNC_FIELDS_FULL,
        cast_limit: cfg.cast_limit,
        pass_name: "episodes",
        conn,
        cache,
    })
    .await?;
    sibling_sources_complete &= sources_ok;

    link_boxset_membership(client, &mut conn, &cache, concurrency, state).await?;
    let (map_rows, sibling_rows) = {
        let mut cache = cache;
        (cache.take_map(), cache.take_siblings())
    };
    let total_seen = n1 + n2 + n3;
    // Compare map rows to map rows: current population (kept current by deltas) vs the
    // distinct ids the rebuild produced. Using processed-item counts here would mix units.
    // An unreadable baseline is not an empty one: propagate and keep the live DB rather
    // than silently disabling shrink protection.
    let previous_count = match MapDb::map_row_count(&cfg.map_db_path) {
        Ok(n) => n,
        Err(e) => {
            drop(conn);
            let _ = std::fs::remove_file(&staging);
            return Err(e);
        }
    };
    let new_map_count = distinct_map_item_count(&map_rows);
    let effective_confirmed_rebuild = confirmed_rebuild
        && match (
            cfg.server_id.as_deref().filter(|s| !s.is_empty()),
            library_identity.as_ref(),
        ) {
            (Some(expected_server_id), Some(probed))
                if probed.server_id != expected_server_id =>
            {
                warn!(
                    expected = %expected_server_id,
                    probed = %probed.server_id,
                    "probed server differs from configured server; disabling confirmed rebuild shrink bypass"
                );
                false
            }
            _ => true,
        };
    if should_abort_swap_for_rebuild(previous_count, new_map_count, effective_confirmed_rebuild) {
        drop(conn);
        let _ = std::fs::remove_file(&staging);
        return Err(JellyError::Other(format!(
            "full sync produced {new_map_count} mapped items vs previous {previous_count}; \
             aborted swap to protect the live library"
        )));
    }
    finalize_staging_db(&mut conn)?;
    drop(conn);

    let staging_swap = staging.clone();
    let target_swap = target.clone();
    let map_path = cfg.map_db_path.clone();
    let map_staging_path = map_rebuild_staging_path(&map_path);
    let publication_id = uuid::Uuid::new_v4().simple().to_string();
    let swap_lock_path = target.with_extension("db.jellykodi.lock");
    let boundary_for_map = sync_boundary.clone();
    if !sibling_sources_complete {
        warn!("full sync left sibling_map_v unset; media source coverage was incomplete");
    }
    let state_swap = Arc::clone(state);
    if state.is_shutting_down() {
        return Err(JellyError::Cancelled);
    }
    let swap_guard = BlockingSwapGuard::new(Arc::clone(state));
    let live_updated = tokio::task::spawn_blocking(move || -> Result<bool> {
        let _swap_guard = swap_guard;
        let _publication_lock = acquire_swap_lock(&publication_lock_path(&map_path))?;
        let _swap_lock = acquire_swap_lock(&swap_lock_path)?;
        let _staging_cleanup = staging_cleanup;
        if let Some(parent) = map_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let _map_staging_cleanup = StagingCleanup::create(map_staging_path.clone())?;
        // Prepare the replacement map completely before touching the live video DB.
        stage_map_rebuild(
            &map_path,
            &map_staging_path,
            &MapRebuildPlan {
                publication_id: &publication_id,
                count: total_seen,
                rows: &map_rows,
                siblings: &sibling_rows,
                sibling_map_complete: sibling_sources_complete,
                delta_boundary: &boundary_for_map,
                identity: library_identity.as_ref(),
            },
        )?;
        let rebase_since = (!identity_switch).then_some(userdata_epoch_before);
        commit_library_pair_with_rebase(
            &publication_id,
            &staging_swap,
            &target_swap,
            &map_staging_path,
            &map_path,
            identity_switch,
            &state_swap,
            rebase_since,
        )
    })
    .await
    .map_err(|e| JellyError::Other(format!("swap join: {e}")))??;
    if identity_switch {
        state.clear_local_userdata_tracking();
    }
    // Once a rename fallback occurs, keep `needs_restart` set until Kodi restarts
    // in a new PID (later in-place backups write to the new inode, not Kodi's old FD).
    if !live_updated {
        state.needs_restart.store(true, Ordering::SeqCst);
    }
    // Only advertise a library generation change once both the Kodi DB and its
    // matching map were published successfully.
    let _ = MapDb::set_meta(&cfg.map_db_path, "needs_full_sync", "0");
    state
        .complete_full_sync(
            total_seen,
            Utc::now().to_rfc3339(),
            format_upgrade_version,
        )
        .await;
    state.clear_last_error().await;
    info!(
        live_updated,
        "full sync complete items≈{total_seen} (roots={n1} seasons={n2} episodes={n3}) -> {}",
        target.display()
    );
    if let Err(e) = widgets::refresh_widgets_now(client, state, WidgetScope::Full).await {
        // A slow widget endpoint must not leave the cache stale after a
        // successful sync; retry once in the background without the IPC deadline.
        warn!("post-sync widget refresh failed: {e}; queuing background retry");
        let err_gen = state.set_last_error(e.to_string()).await;
        let client = client.clone();
        let state = Arc::clone(state);
        tokio::spawn(async move {
            match widgets::refresh_widgets_background(&client, &state, WidgetScope::Full).await {
                Ok(()) => state.clear_last_error_if_gen(err_gen).await,
                Err(e) => warn!("post-sync widget retry failed: {e}"),
            }
        });
    }
    Ok(())
}

struct SyncPass<'a> {
    client: &'a JellyfinClient,
    cfg: &'a Config,
    state: &'a Arc<AppState>,
    concurrency: usize,
    include_types: &'a str,
    fields: &'a str,
    cast_limit: usize,
    pass_name: &'a str,
    conn: rusqlite::Connection,
    cache: FkCache,
}

/// Fetch one IncludeItemTypes set with overlapping HTTP + single-threaded SQLite writer.
async fn sync_pass(pass: SyncPass<'_>) -> Result<(rusqlite::Connection, FkCache, u64, bool)> {
    let SyncPass {
        client,
        cfg,
        state,
        concurrency,
        include_types,
        fields,
        cast_limit,
        pass_name,
        conn,
        cache,
    } = pass;
    let page = cfg.sync_page_size;
    let t_pass = Instant::now();
    let sources_complete = Arc::new(std::sync::atomic::AtomicBool::new(true));

    if state.is_cancelled() {
        return Err(JellyError::Cancelled);
    }
    let first = client.items_page(include_types, 0, page, fields).await?;
    let total = first.total_record_count.unwrap_or(first.items.len() as u64);
    info!(pass = pass_name, total, "sync pass begin");
    state.set_sync_progress(pass_name, 0, total);

    let (tx, rx) = mpsc::channel::<Vec<JellyfinItem>>(8);
    let client_db = client.clone();
    let state_writer = Arc::clone(state);
    let pass_owned = pass_name.to_string();

    let writer =
        tokio::task::spawn_blocking(move || -> Result<(rusqlite::Connection, FkCache, u64)> {
            let mut conn = conn;
            let mut cache = cache;
            let mut buf: Vec<JellyfinItem> = Vec::with_capacity(SQLITE_COMMIT_EVERY);
            let mut written = 0u64;
            let mut rx = rx;

            let mut flush = |buf: &mut Vec<JellyfinItem>,
                             conn: &mut rusqlite::Connection,
                             cache: &mut FkCache|
             -> Result<()> {
                if buf.is_empty() {
                    return Ok(());
                }
                let t0 = Instant::now();
                let n = buf.len();
                bulk_insert_items(conn, cache, &client_db, buf, cast_limit)?;
                written += n as u64;
                info!(
                    db_ms = t0.elapsed().as_millis() as u64,
                    n, written, "sqlite flush"
                );
                state_writer.set_sync_progress(&pass_owned, written, total);
                buf.clear();
                Ok(())
            };

            while let Some(batch) = rx.blocking_recv() {
                if state_writer.is_cancelled() {
                    return Err(JellyError::Cancelled);
                }
                buf.extend(batch);
                if buf.len() >= SQLITE_COMMIT_EVERY {
                    flush(&mut buf, &mut conn, &mut cache)?;
                }
            }
            flush(&mut buf, &mut conn, &mut cache)?;
            Ok((conn, cache, written))
        });

    // Page 0
    let (first_items, page_complete) =
        attach_movie_versions(client, filter_primary_versions(first.items)).await?;
    if !page_complete {
        sources_complete.store(false, Ordering::Relaxed);
    }
    if !first_items.is_empty() {
        tx.send(first_items)
            .await
            .map_err(|e| JellyError::Other(format!("sync channel: {e}")))?;
    }

    let offsets: Vec<u32> = (1u32..)
        .map(|i| i.saturating_mul(page))
        .take_while(|&o| (o as u64) < total)
        .collect();

    let client_f = client.clone();
    let include = include_types.to_string();
    let fields_s = fields.to_string();
    let sources_complete_pages = Arc::clone(&sources_complete);
    let cancel_pages = Arc::clone(state);

    let fetched = stream::iter(offsets)
        .map(|offset| {
            let c = client_f.clone();
            let inc = include.clone();
            let f = fields_s.clone();
            let coverage = Arc::clone(&sources_complete_pages);
            let cancel = Arc::clone(&cancel_pages);
            async move {
                if cancel.is_cancelled() {
                    return Err(JellyError::Cancelled);
                }
                let t0 = Instant::now();
                let env = c.items_page(&inc, offset, page, &f).await?;
                let fetch_ms = t0.elapsed().as_millis() as u64;
                let (items, page_complete) =
                    attach_movie_versions(&c, filter_primary_versions(env.items)).await?;
                if !page_complete {
                    coverage.store(false, Ordering::Relaxed);
                }
                Ok::<_, JellyError>((offset, items, fetch_ms))
            }
        })
        .buffer_unordered(concurrency.max(1))
        .try_for_each(|(offset, items, fetch_ms)| {
            let tx = tx.clone();
            async move {
                info!(
                    pass = pass_name,
                    offset,
                    fetch_ms,
                    n = items.len(),
                    "fetched"
                );
                if !items.is_empty() {
                    tx.send(items)
                        .await
                        .map_err(|e| JellyError::Other(format!("sync channel: {e}")))?;
                }
                Ok(())
            }
        })
        .await;

    drop(tx);
    let joined = writer
        .await
        .map_err(|e| JellyError::Other(format!("writer join: {e}")))?;
    if let Err(write_err) = &joined {
        warn!(pass = pass_name, "sqlite writer failed: {write_err}");
    }
    fetched?;
    let (conn, cache, written) = joined?;

    info!(
        pass = pass_name,
        written,
        pass_ms = t_pass.elapsed().as_millis() as u64,
        "sync pass complete"
    );
    Ok((
        conn,
        cache,
        written,
        sources_complete.load(Ordering::Relaxed),
    ))
}

async fn fetch_media_sources_with_retry(
    client: &JellyfinClient,
    ids: &[String],
) -> Result<Vec<(String, Vec<crate::jellyfin::types::MediaSource>)>> {
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match client.items_media_sources(ids).await {
            Ok(pairs) => return Ok(pairs),
            Err(e) if is_transient_error(&e) && attempts < 3 => {
                warn!(
                    attempt = attempts,
                    n = ids.len(),
                    "transient error fetching media sources ({e}); retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(500 * u64::from(attempts)))
                    .await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Library queries hide alternate version items. Batch-pull MediaSources for items with >1 version.
fn multi_version_sources_covered(requested: &[String], fetched: &[(String, usize)]) -> bool {
    let counts: std::collections::HashMap<&str, usize> = fetched
        .iter()
        .map(|(id, count)| (id.as_str(), *count))
        .collect();
    requested
        .iter()
        .all(|id| counts.get(id.as_str()).copied().unwrap_or(0) > 1)
}

async fn attach_movie_versions(
    client: &JellyfinClient,
    mut items: Vec<JellyfinItem>,
) -> Result<(Vec<JellyfinItem>, bool)> {
    const BATCH: usize = 50;
    let ids: Vec<String> = items
        .iter()
        .filter(|it| {
            matches!(it.item_type.as_str(), "Movie" | "Episode")
                && it.media_source_count.unwrap_or(0) > 1
                && it.media_sources.as_ref().map_or(0, |s| s.len()) <= 1
        })
        .map(|it| it.id.clone())
        .collect();
    if ids.is_empty() {
        return Ok((items, true));
    }
    let chunks: Vec<Vec<String>> = ids.chunks(BATCH).map(|c| c.to_vec()).collect();
    let fetched: Vec<Vec<(String, Vec<crate::jellyfin::types::MediaSource>)>> = stream::iter(chunks)
        .map(|chunk| {
            let client = client.clone();
            async move {
                let batch_err = match fetch_media_sources_with_retry(&client, &chunk).await {
                    Ok(pairs) => return Ok::<_, JellyError>(pairs),
                    Err(e) => e,
                };
                if is_transient_error(&batch_err) {
                    return Err(batch_err);
                }
                if chunk.len() <= 1 {
                    if is_missing_item(&batch_err) {
                        warn!(id = %chunk[0], "multi-version item vanished during sync (404); skipping");
                        return Ok(Vec::new());
                    }
                    return Err(batch_err);
                }
                warn!(
                    n = chunk.len(),
                    "batch media sources failed ({batch_err}); isolating per-item"
                );
                let mut out = Vec::with_capacity(chunk.len());
                for id in chunk {
                    match fetch_media_sources_with_retry(&client, std::slice::from_ref(&id)).await {
                        Ok(pairs) => out.extend(pairs),
                        Err(e) if is_missing_item(&e) => {
                            warn!(id, "multi-version item vanished during sync (404); skipping");
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(out)
            }
        })
        .buffer_unordered(4)
        .try_collect()
        .await?;
    let by_id: std::collections::HashMap<String, Vec<crate::jellyfin::types::MediaSource>> =
        fetched.into_iter().flatten().collect();
    for item in &mut items {
        if let Some(sources) = by_id.get(&item.id)
            && sources.len() > 1
        {
            item.media_sources = Some(sources.clone());
        }
    }
    let fetched_counts: Vec<(String, usize)> = by_id
        .iter()
        .map(|(id, sources)| (id.clone(), sources.len()))
        .collect();
    let complete = multi_version_sources_covered(&ids, &fetched_counts);
    Ok((items, complete))
}

/// Keep alternate movie files (stored as extra videoversions). Drop alternate
/// episodes so a title does not appear twice in a season.
fn alternate_primary_id(item: &JellyfinItem) -> Option<&str> {
    item.primary_version_id
        .as_deref()
        .filter(|pid| *pid != item.id.as_str())
}

fn is_missing_item(err: &JellyError) -> bool {
    matches!(err, JellyError::Api(msg) if msg.starts_with("404"))
}

fn is_transient_error(err: &JellyError) -> bool {
    match err {
        JellyError::Http(_) | JellyError::Offline => true,
        JellyError::Api(msg) => {
            msg.starts_with('5') || msg.starts_with("429") || msg.starts_with("408")
        }
        _ => false,
    }
}

fn filter_primary_versions(items: Vec<JellyfinItem>) -> Vec<JellyfinItem> {
    items
        .into_iter()
        .filter(|it| {
            let alternate = matches!(&it.primary_version_id, Some(pid) if pid != &it.id);
            !(alternate && it.item_type == "Episode")
        })
        .collect()
}

async fn link_boxset_membership(
    client: &JellyfinClient,
    conn: &mut rusqlite::Connection,
    cache: &FkCache,
    concurrency: usize,
    state: &Arc<AppState>,
) -> Result<()> {
    let pairs = cache.boxset_pairs();
    let total = pairs.len();
    if total == 0 {
        return Ok(());
    }
    let t0 = Instant::now();
    // BoxSet child queries are tiny (~2 KB flat ParentId lookups); parallelize safely.
    let workers = if concurrency <= 1 {
        1
    } else {
        (concurrency * 2).clamp(6, 12)
    };
    info!(total, workers, "sync pass begin pass=\"collections\"");
    state.set_sync_progress("collections", 0, total as u64);
    let mut done = 0usize;
    let mut links: Vec<(i64, i64)> = Vec::new();
    let mut s = stream::iter(pairs)
        .map(|(boxset_id, set_id)| {
            let client = client.clone();
            async move {
                let mut attempts = 0u32;
                loop {
                    attempts += 1;
                    match client.boxset_movie_ids(&boxset_id).await {
                        Ok(ids) => return Ok::<_, JellyError>((set_id, ids)),
                        Err(e) if is_missing_item(&e) => {
                            warn!(boxset_id, "boxset vanished during sync (404); skipping");
                            return Ok((set_id, Vec::new()));
                        }
                        Err(e) if is_transient_error(&e) && attempts < 3 => {
                            warn!(
                                attempt = attempts,
                                boxset_id,
                                "transient error fetching boxset children ({e}); retrying"
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(
                                500 * u64::from(attempts),
                            ))
                            .await;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        })
        .buffer_unordered(workers);
    while let Some(res) = s.next().await {
        if state.is_cancelled() {
            return Err(JellyError::Cancelled);
        }
        let (set_id, movie_ids) = res?;
        done += 1;
        for jf_id in movie_ids {
            if let Some(movie_id) = cache.movie_id(&jf_id) {
                links.push((movie_id, set_id));
            }
        }
        if done.is_multiple_of(200) || done == total {
            state.set_sync_progress("collections", done as u64, total as u64);
            info!(
                done,
                total,
                linked = links.len(),
                elapsed_ms = t0.elapsed().as_millis() as u64,
                "collections progress"
            );
        }
    }
    schema::set_movie_collections(conn, &links)?;
    info!(
        sets = total,
        linked = links.len(),
        pass_ms = t0.elapsed().as_millis() as u64,
        "sync pass complete pass=\"collections\""
    );
    Ok(())
}

/// A structural change (item added/removed) or an explicit `LibraryChanged`
/// event must rebuild library-derived widgets; plain userdata churn must not.
fn delta_refresh_scope(structural: bool, library_changed: bool) -> WidgetScope {
    if structural || library_changed {
        WidgetScope::Full
    } else {
        WidgetScope::UserData
    }
}

/// `ItemsUpdated` can carry library metadata changes (e.g. a renamed BoxSet)
/// even when reconciliation inserts or deletes nothing.
fn structural_from_labels(added: u32, removed: u32, metadata_updated: bool) -> bool {
    added > 0 || removed > 0 || metadata_updated
}

#[derive(Debug, Clone, Copy, Default)]
struct DeltaChanges {
    /// The batch contained items that were applied to the local library.
    applied: bool,
    /// The batch inserted or deleted items, so library-derived widgets changed.
    structural: bool,
}

/// Startup catch-up runs after the initial Full refresh. Any applied batch can
/// make widgets stale; an empty no-op batch must not trigger another refresh.
fn catchup_refresh_scope(changes: DeltaChanges, library_changed: bool) -> Option<WidgetScope> {
    if changes.applied || changes.structural || library_changed {
        Some(delta_refresh_scope(changes.structural, library_changed))
    } else {
        None
    }
}

async fn reconcile_pending_stopped_reports(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
) {
    const RECONCILE_PASS_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
    let pending = state.pending_stopped_reports_matching(|key| client.account_key_matches(key));
    if pending.is_empty() {
        return;
    }
    let deadline = Instant::now() + RECONCILE_PASS_BUDGET;
    for (canonical_id, report) in pending {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            warn!("stopped-report reconciliation budget exhausted; deferring remaining reports");
            break;
        };
        if remaining.is_zero() {
            break;
        }
        if state.library_transition_pending() || !client.account_key_matches(&report.account_key) {
            continue;
        }
        // Hold the canonical item's stop gate across the live-queue epoch check
        // and POST so reconciliation serializes with both stop writes and PLAYED.
        let gate = state.stop_gate(&canonical_id).await;
        let stop_guard = gate.lock().await;
        if state.library_transition_pending()
            || !client.account_key_matches(&report.account_key)
            || !state.pending_stopped_report_matches_epoch(&canonical_id, report.write_epoch)
        {
            drop(stop_guard);
            state.release_stop_gate(&canonical_id, &gate).await;
            continue;
        }
        let outcome = tokio::time::timeout(
            remaining,
            client.reporting_stopped(
                &report.item_id,
                &report.media_source_id,
                &report.play_session_id,
                report.position_ticks,
                report.duration_ticks,
                &report.play_method,
                report.failed,
                &report.next_media_type,
            ),
        )
        .await;
        drop(stop_guard);
        state.release_stop_gate(&canonical_id, &gate).await;
        let outcome = match outcome {
            Ok(inner) => inner,
            Err(_elapsed) => {
                warn!(
                    item = %canonical_id,
                    "timed out reconciling pending reporting_stopped; deferring remaining reports"
                );
                break;
            }
        };
        let terminal_missing = matches!(&outcome, Err(e) if is_missing_item(e));
        let connectivity_failure = matches!(
            &outcome,
            Err(JellyError::Offline)
        ) || matches!(
            &outcome,
            Err(JellyError::Http(e)) if e.is_connect() || e.is_timeout()
        );
        match outcome {
            Ok(()) => {
                info!(
                    item = %canonical_id,
                    "reconciled previously failed reporting_stopped"
                );
            }
            Err(_) if terminal_missing => {
                info!(
                    item = %canonical_id,
                    "clearing unsent stop marker for item missing on server"
                );
            }
            Err(e) => {
                warn!(
                    item = %canonical_id,
                    error = %e,
                    "failed to reconcile pending reporting_stopped; keeping unsent marker"
                );
                if connectivity_failure {
                    break;
                }
                continue;
            }
        }
        let mut aliases = schema::MapDb::sibling_ids(&cfg.map_db_path, &canonical_id)
            .unwrap_or_default();
        if report.item_id != canonical_id {
            aliases.push(report.item_id.clone());
        }
        let _guard = state.userdata_lock.lock().await;
        if state.library_transition_pending() || !client.account_key_matches(&report.account_key) {
            continue;
        }
        if state.acknowledge_pending_stopped_report(&canonical_id, report.write_epoch, &aliases) {
            state.userdata_epoch.fetch_add(1, Ordering::SeqCst);
            if !terminal_missing {
                state.queue_userdata_refresh(&canonical_id);
            }
        }
    }
}

async fn delta_sync(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
    last_update: &str,
) -> Result<DeltaChanges> {
    reconcile_pending_stopped_reports(client, cfg, state).await;
    match client.kodisync_items(last_update).await {
        Ok(resp) => {
            let items = resp.into_items();
            let mut added = 0u32;
            let mut removed = 0u32;
            let mut updated = 0u32;
            let mut library_metadata_update = false;
            for it in &items {
                match it.change_type.as_deref() {
                    Some("Removed") => removed += 1,
                    Some("Added") => added += 1,
                    Some("Updated") => {
                        // ItemsUpdated covers library metadata (e.g. renamed
                        // BoxSets) even without a WebSocket LibraryChanged signal.
                        updated += 1;
                        library_metadata_update = true;
                    }
                    _ => updated += 1,
                }
                tracing::debug!(
                    item_id = ?it.item_id,
                    item_type = ?it.item_type,
                    change = ?it.change_type,
                    "kodisync item"
                );
            }
            info!(
                "kodisync delta items={} added={added} updated={updated} removed={removed}",
                items.len()
            );
            let applied = !items.is_empty();
            let mut structural = structural_from_labels(added, removed, library_metadata_update);
            if structural {
                // Preserve the Full requirement even if reconciliation fails
                // (e.g. a metadata update whose detail request returns 503).
                state.mark_library_changed();
            }
            if applied {
                let res = apply_kodisync(client, cfg, state, &items).await;
                state.bump_library_gen();
                let result = res?;
                structural |= result;
            }
            let targeted = state.take_pending_userdata_refreshes();
            if !targeted.is_empty() {
                let videos = match find_or_create_myvideos_path(&cfg.kodi_db_dir) {
                    Ok(p) => p,
                    Err(e) => {
                        for id in targeted {
                            state.queue_userdata_refresh(&id);
                        }
                        return Err(e);
                    }
                };
                for id in targeted {
                    let ud_epoch = state.userdata_epoch();
                    match client.get_item(&id).await {
                        Ok(item) => match apply_userdata_guarded(
                            state,
                            &videos,
                            &cfg.map_db_path,
                            &id,
                            &item,
                            ud_epoch,
                        )
                        .await
                        {
                            Ok(UserDataGuardOutcome::Applied) => {
                                state.bump_library_gen();
                            }
                            Ok(UserDataGuardOutcome::ProtectedUnsent) => {
                                tracing::debug!(
                                    item = %id,
                                    "targeted userdata refresh kept unsent local playback"
                                );
                            }
                            Err(e) => {
                                warn!("targeted userdata refresh for {id} skipped; will retry on next poll: {e}");
                                state.queue_userdata_refresh(&id);
                            }
                        },
                        Err(e) if is_missing_item(&e) => {
                            warn!("targeted userdata refresh dropped missing item {id}: {e}");
                        }
                        Err(e) => {
                            warn!("targeted userdata refresh fetch for {id} failed; will retry on next poll: {e}");
                            state.queue_userdata_refresh(&id);
                        }
                    }
                }
            }
            Ok(DeltaChanges {
                applied,
                structural,
            })
        }
        Err(e) => {
            warn!("kodisync unavailable ({e})");
            Err(e)
        }
    }
}

async fn map_lookup(
    map_path: &std::path::Path,
    id: &str,
) -> Result<Option<schema::MappedRow>> {
    let map_path = map_path.to_path_buf();
    let id = id.to_string();
    tokio::task::spawn_blocking(move || MapDb::lookup(&map_path, &id))
        .await
        .map_err(|e| JellyError::Other(format!("map lookup join: {e}")))?
}

/// Remembers sibling versions skipped in a delta batch until parent reconciliation finishes.
#[derive(Default)]
struct SiblingQueue {
    selected_for: std::collections::HashMap<String, String>,
    fallbacks: std::collections::HashMap<String, Vec<JellyfinItem>>,
    promoted: std::collections::HashMap<String, String>,
}

impl SiblingQueue {
    fn represented(&self, item_id: &str, siblings: &[String]) -> Option<String> {
        std::iter::once(item_id)
            .chain(siblings.iter().map(String::as_str))
            .find_map(|id| self.selected_for.get(id).cloned())
    }

    fn defer(&mut self, selected: String, item: JellyfinItem) {
        self.fallbacks.entry(selected).or_default().push(item);
    }

    fn mark_selected(&mut self, item_id: &str, siblings: &[String]) {
        self.selected_for
            .insert(item_id.to_string(), item_id.to_string());
        for sib in siblings {
            self.selected_for.insert(sib.clone(), item_id.to_string());
        }
    }

    /// One fallback whose selected item is no longer queued. A survivor stays the only insert.
    fn promote_one(&mut self, present: &std::collections::HashSet<String>) -> Option<JellyfinItem> {
        let keys: Vec<String> = self.fallbacks.keys().cloned().collect();
        for selected in keys {
            if present.contains(&selected) {
                self.fallbacks.remove(&selected);
                continue;
            }
            if let Some(prev) = self.promoted.get(&selected)
                && present.contains(prev)
            {
                self.fallbacks.remove(&selected);
                continue;
            }
            let Some(alts) = self.fallbacks.get_mut(&selected) else {
                continue;
            };
            if alts.is_empty() {
                continue;
            }
            let alt = alts.remove(0);
            self.promoted.insert(selected, alt.id.clone());
            return Some(alt);
        }
        None
    }
}

async fn apply_kodisync(
    client: &JellyfinClient,
    cfg: &Config,
    state: &Arc<AppState>,
    items: &[crate::jellyfin::types::KodiSyncQueueItem],
) -> Result<bool> {
    let videos = find_or_create_myvideos_path(&cfg.kodi_db_dir)?;
    let map_path = cfg.map_db_path.clone();
    let batch_epoch = state.userdata_epoch();
    let mut structural = false;
    let mut to_insert = Vec::new();
    let mut to_update: Vec<(JellyfinItem, bool)> = Vec::new();
    let mut pending_boxsets: Vec<String> = Vec::new();
    let mut rebuilt = std::collections::HashSet::new();
    let mut queued_ids = std::collections::HashSet::new();
    let mut sibling_queue = SiblingQueue::default();
    let mut first_err: Option<JellyError> = None;
    let mut record_err = |err: JellyError| {
        warn!("{err}");
        if first_err.is_none() {
            first_err = Some(err);
        }
    };
    for it in items {
        let Some(id) = it.item_id.as_deref() else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        match it.change_type.as_deref() {
            Some("Removed") => {
                // A delete can commit before returning an error; record the
                // library change first so the error path still requests Full.
                structural = true;
                state.mark_library_changed();
                let videos = videos.clone();
                let map_path = map_path.clone();
                let id_owned = id.to_string();
                let res = tokio::task::spawn_blocking(move || {
                    delete_mapped(&videos, &map_path, &id_owned)
                })
                .await
                .map_err(|e| JellyError::Other(format!("delete join: {e}")))
                .and_then(|r| r);
                if let Err(e) = res {
                    record_err(e);
                }
            }
            _ => {
                let ud_epoch = state.userdata_epoch();
                let item = match client.get_item(id).await {
                    Ok(item) => item,
                    Err(e) if is_missing_item(&e) => {
                        // The delete may commit before erroring; mark first.
                        structural = true;
                        state.mark_library_changed();
                        let videos_del = videos.clone();
                        let map_del = map_path.clone();
                        let id_del = id.to_string();
                        let res = tokio::task::spawn_blocking(move || {
                            delete_mapped(&videos_del, &map_del, &id_del)
                        })
                        .await
                        .map_err(|e| JellyError::Other(format!("delete join: {e}")))
                        .and_then(|r| r);
                        if let Err(e) = res {
                            record_err(e);
                        }
                        continue;
                    }
                    Err(e) => {
                        record_err(JellyError::Other(format!(
                            "delta get_item {id} failed: {e}"
                        )));
                        continue;
                    }
                };
                if let Some(pid) = alternate_primary_id(&item) {
                    let pid_known = match map_lookup(&map_path, pid).await {
                        Ok(row) => row.is_some(),
                        Err(e) => {
                            record_err(JellyError::Other(format!(
                                "delta primary lookup {pid} failed: {e}"
                            )));
                            continue;
                        }
                    };
                    if !rebuilt.contains(pid) && pid_known {
                        match client.get_item(pid).await {
                            Ok(primary) => {
                                let _guard = state.userdata_lock.lock().await;
                                if state.is_local_userdata_in_flight(pid).await
                                    || state.is_local_userdata_in_flight(id).await
                                    || state.userdata_epoch() != ud_epoch
                                {
                                    record_err(JellyError::Other(format!(
                                        "delta primary {pid} userdata superseded by local playback"
                                    )));
                                    continue;
                                }
                                let related = related_userdata_ids(&map_path, pid, &primary);
                                let protect_unsent = state.has_unsent_local_userdata(id)
                                    || related
                                        .iter()
                                        .any(|rid| state.has_unsent_local_userdata(rid));
                                if protect_unsent {
                                    info!(
                                        item = %pid,
                                        "preserving unsent local playback on delta primary refresh"
                                    );
                                }
                                let videos_v = videos.clone();
                                let map_v = map_path.clone();
                                let pid_owned = pid.to_string();
                                let res = tokio::task::spawn_blocking(move || -> Result<()> {
                                    refresh_item_versions(&videos_v, &map_v, &primary)?;
                                    if protect_unsent {
                                        Ok(())
                                    } else {
                                        apply_item_userdata(&videos_v, &map_v, &pid_owned, &primary)
                                    }
                                })
                                .await
                                .map_err(|e| JellyError::Other(format!("version join: {e}")))
                                .and_then(|r| r);
                                match res {
                                    Ok(()) => {
                                        rebuilt.insert(pid.to_string());
                                    }
                                    Err(e) => record_err(e),
                                }
                            }
                            Err(e) if is_missing_item(&e) => {
                                warn!("delta primary {pid} is gone: {e}");
                            }
                            Err(e) => {
                                record_err(JellyError::Other(format!(
                                    "delta primary {pid} failed: {e}"
                                )));
                            }
                        }
                    }
                    continue;
                }
                match apply_userdata_guarded(state, &videos, &map_path, id, &item, ud_epoch).await {
                    Ok(UserDataGuardOutcome::Applied) => {}
                    Ok(UserDataGuardOutcome::ProtectedUnsent) => {
                        info!(
                            item = %id,
                            "preserving unsent local playback while applying delta metadata"
                        );
                    }
                    Err(e) => {
                        record_err(e);
                        continue;
                    }
                }
                let known = match map_lookup(&map_path, id).await {
                    Ok(row) => row.is_some(),
                    Err(e) => {
                        record_err(JellyError::Other(format!(
                            "delta map lookup {id} failed: {e}"
                        )));
                        continue;
                    }
                };
                let kind = item.item_type.as_str();
                let keep = matches!(kind, "Movie" | "Series" | "Season" | "Episode" | "BoxSet");
                if known && keep {
                    let needs_versions =
                        matches!(kind, "Movie" | "Episode") && !rebuilt.contains(id);
                    to_update.push((item.clone(), needs_versions));
                    if kind == "BoxSet" {
                        pending_boxsets.push(id.to_string());
                    }
                }
                if !known && keep && it.change_type.as_deref() != Some("Removed") {
                    if matches!(kind, "Episode" | "Movie") {
                        let siblings =
                            crate::jellyfin::sibling_version_ids(&item.id, Some(&item), &[]);
                        let mut mapped_sib: Option<String> = None;
                        let mut lookup_failed = false;
                        for sib in &siblings {
                            match map_lookup(&map_path, sib).await {
                                Ok(Some(_)) => {
                                    mapped_sib = Some(sib.clone());
                                    break;
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    record_err(JellyError::Other(format!(
                                        "delta sibling lookup {sib} failed: {e}"
                                    )));
                                    lookup_failed = true;
                                    break;
                                }
                            }
                        }
                        if lookup_failed {
                            continue;
                        }
                        if let Some(mapped_sib) = mapped_sib {
                            let mut sib_gone = false;
                            if !rebuilt.contains(mapped_sib.as_str()) {
                                match client.get_item(&mapped_sib).await {
                                    Ok(primary) => {
                                        let _guard = state.userdata_lock.lock().await;
                                        if state.is_local_userdata_in_flight(&mapped_sib).await
                                            || state.is_local_userdata_in_flight(id).await
                                            || state.userdata_epoch() != ud_epoch
                                        {
                                            record_err(JellyError::Other(format!(
                                                "delta sibling {mapped_sib} userdata superseded by local playback"
                                            )));
                                            continue;
                                        }
                                        let related = related_userdata_ids(
                                            &map_path,
                                            &mapped_sib,
                                            &primary,
                                        );
                                        let protect_unsent = state.has_unsent_local_userdata(id)
                                            || related
                                                .iter()
                                                .any(|rid| state.has_unsent_local_userdata(rid));
                                        if protect_unsent {
                                            info!(
                                                item = %mapped_sib,
                                                "preserving unsent local playback on delta sibling refresh"
                                            );
                                        }
                                        let videos_v = videos.clone();
                                        let map_v = map_path.clone();
                                        let sib_id = mapped_sib.clone();
                                        let item_ud = item.clone();
                                        let res = tokio::task::spawn_blocking(
                                            move || -> Result<()> {
                                                refresh_item_versions(&videos_v, &map_v, &primary)?;
                                                if protect_unsent {
                                                    return Ok(());
                                                }
                                                let ud_src = if item_ud.user_data.is_some() {
                                                    &item_ud
                                                } else {
                                                    &primary
                                                };
                                                apply_item_userdata(
                                                    &videos_v, &map_v, &sib_id, ud_src,
                                                )
                                            },
                                        )
                                        .await
                                        .map_err(|e| {
                                            JellyError::Other(format!("version join: {e}"))
                                        })
                                        .and_then(|r| r);
                                        match res {
                                            Ok(()) => {
                                                rebuilt.insert(mapped_sib.clone());
                                            }
                                            Err(e) => {
                                                record_err(e);
                                                continue;
                                            }
                                        }
                                    }
                                    Err(e) if is_missing_item(&e) => {
                                        warn!(
                                            "delta sibling {mapped_sib} is gone: {e}; reconciling stale mapping"
                                        );
                                        // The delete may commit before erroring; mark first.
                                        structural = true;
                                        state.mark_library_changed();
                                        let videos_del = videos.clone();
                                        let map_del = map_path.clone();
                                        let sib_del = mapped_sib.clone();
                                        let res = tokio::task::spawn_blocking(move || {
                                            delete_mapped(&videos_del, &map_del, &sib_del)
                                        })
                                        .await
                                        .map_err(|e| {
                                            JellyError::Other(format!("delete join: {e}"))
                                        })
                                        .and_then(|r| r);
                                        if let Err(e) = res {
                                            record_err(e);
                                            continue;
                                        }
                                        sib_gone = true;
                                    }
                                    Err(e) => {
                                        record_err(JellyError::Other(format!(
                                            "delta sibling {mapped_sib} failed: {e}"
                                        )));
                                        continue;
                                    }
                                }
                            } else if let Err(e) = apply_userdata_guarded(
                                state,
                                &videos,
                                &map_path,
                                &mapped_sib,
                                &item,
                                ud_epoch,
                            )
                            .await
                            {
                                record_err(e);
                                continue;
                            }
                            if !sib_gone {
                                continue;
                            }
                        }
                        if let Some(selected) = sibling_queue.represented(&item.id, &siblings) {
                            sibling_queue.defer(selected, item);
                            continue;
                        }
                        sibling_queue.mark_selected(&item.id, &siblings);
                        for sib in siblings {
                            queued_ids.insert(sib);
                        }
                    } else if queued_ids.contains(&item.id) {
                        continue;
                    }
                    queued_ids.insert(item.id.clone());
                    to_insert.push(item);
                }
            }
        }
    }
    // Ensure parent seasons exist before inserting new episodes in a delta batch.
    let mut parent_fetch_failed = false;
    if let Err(e) = ensure_parent_seasons(
        &mut to_insert,
        &mut queued_ids,
        &map_path,
        |id| async move { client.get_item(&id).await },
    )
    .await
    {
        parent_fetch_failed = true;
        record_err(e);
    }
    loop {
        let present: std::collections::HashSet<String> =
            to_insert.iter().map(|it| it.id.clone()).collect();
        let Some(alt) = sibling_queue.promote_one(&present) else {
            break;
        };
        queued_ids.insert(alt.id.clone());
        to_insert.push(alt);
        if let Err(e) = ensure_parent_seasons(
            &mut to_insert,
            &mut queued_ids,
            &map_path,
            |id| async move { client.get_item(&id).await },
        )
        .await
        {
            parent_fetch_failed = true;
            record_err(e);
            break;
        }
    }
    if parent_fetch_failed {
        let batch_ids: std::collections::HashSet<String> =
            to_insert.iter().map(|it| it.id.clone()).collect();
        let mut kept = Vec::with_capacity(to_insert.len());
        for it in to_insert {
            if it.item_type == "Episode" {
                let season_ok = match it.season_id.as_deref().filter(|s| !s.is_empty()) {
                    Some(sid) => {
                        batch_ids.contains(sid)
                            || map_lookup(&map_path, sid).await.ok().flatten().is_some()
                    }
                    None => true,
                };
                let series_ok = match it.series_id.as_deref().filter(|s| !s.is_empty()) {
                    Some(sid) => {
                        batch_ids.contains(sid)
                            || map_lookup(&map_path, sid).await.ok().flatten().is_some()
                    }
                    None => true,
                };
                if !season_ok || !series_ok {
                    warn!(
                        "skipping episode {} because parent season/series could not be resolved",
                        it.id
                    );
                    continue;
                }
            }
            kept.push(it);
        }
        to_insert = kept;
    }
    if !to_update.is_empty() {
        let videos_u = videos.clone();
        let map_u = map_path.clone();
        let client_u = client.clone();
        let cast_limit = cfg.cast_limit;
        let version_ids: std::collections::HashSet<String> = to_update
            .iter()
            .filter(|(_, needs)| *needs)
            .map(|(it, _)| it.id.clone())
            .collect();
        let items_u: Vec<JellyfinItem> = to_update.into_iter().map(|(it, _)| it).collect();
        let res = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let mut msgs = Vec::new();
            for (id, e) in
                schema::update_mapped_items(&videos_u, &map_u, &client_u, &items_u, cast_limit)?
            {
                msgs.push(format!("delta update {id} failed: {e}"));
            }
            for item_u in &items_u {
                if version_ids.contains(&item_u.id)
                    && let Err(e) = refresh_item_versions(&videos_u, &map_u, item_u)
                {
                    msgs.push(format!("delta refresh_item_versions {} failed: {e}", item_u.id));
                }
            }
            Ok(msgs)
        })
        .await
        .map_err(|e| JellyError::Other(format!("update join: {e}")))
        .and_then(|r| r);
        match res {
            Ok(msgs) => {
                for msg in msgs {
                    record_err(JellyError::Other(msg));
                }
            }
            Err(e) => record_err(JellyError::Other(format!("delta update batch failed: {e}"))),
        }
    }
    to_insert.sort_by_key(|it| match it.item_type.as_str() {
        "Movie" | "Series" | "BoxSet" => 0u8,
        "Season" => 1u8,
        "Episode" => 2u8,
        _ => 3u8,
    });
    if !to_insert.is_empty() {
        // Inserts can partially commit before erroring; mark first.
        structural = true;
        state.mark_library_changed();
        if let Err(e) = insert_live_items_guarded(
            state,
            &videos,
            &map_path,
            client,
            &to_insert,
            cfg.cast_limit,
            batch_epoch,
        )
        .await
        {
            record_err(e);
        }
    }
    // Refresh BoxSet memberships after new movies in this batch have been inserted and mapped.
    for id in pending_boxsets {
        match client.boxset_movie_ids(&id).await {
            Ok(movie_ids) => {
                let videos_b = videos.clone();
                let map_b = map_path.clone();
                let id_b = id.clone();
                let res = tokio::task::spawn_blocking(move || {
                    replace_boxset_membership(&videos_b, &map_b, &id_b, &movie_ids)
                })
                .await
                .map_err(|e| JellyError::Other(format!("boxset join: {e}")))
                .and_then(|r| r);
                if let Err(e) = res {
                    record_err(JellyError::Other(format!(
                        "delta boxset membership {id} failed: {e}"
                    )));
                }
            }
            Err(e) => {
                record_err(JellyError::Other(format!(
                    "delta boxset_movie_ids {id} failed: {e}"
                )));
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(structural)
}

async fn insert_live_items_guarded(
    state: &Arc<AppState>,
    videos: &std::path::Path,
    map_path: &std::path::Path,
    client: &JellyfinClient,
    to_insert: &[JellyfinItem],
    cast_limit: usize,
    expected_epoch: u64,
) -> Result<()> {
    let _guard = state.userdata_lock.lock().await;
    if queued_insert_blocked(state, to_insert, expected_epoch).await {
        return Err(JellyError::Other(
            "delta insert superseded by local playback".into(),
        ));
    }
    let videos_db = videos.to_path_buf();
    let map_db = map_path.to_path_buf();
    let client_db = client.clone();
    let items_db = to_insert.to_vec();
    tokio::task::spawn_blocking(move || {
        insert_live_items(&videos_db, &map_db, &client_db, &items_db, cast_limit)
    })
    .await
    .map_err(|e| JellyError::Other(format!("insert join: {e}")))??;
    Ok(())
}

async fn queued_insert_blocked(
    state: &Arc<AppState>,
    to_insert: &[JellyfinItem],
    expected_epoch: u64,
) -> bool {
    for item in to_insert {
        let mut ids = crate::jellyfin::sibling_version_ids(&item.id, Some(item), &[]);
        ids.push(item.id.clone());
        for id in ids {
            if state.userdata_begun_epoch(&id) > expected_epoch
                || state.is_local_userdata_in_flight(&id).await
            {
                return true;
            }
        }
    }
    false
}

fn related_userdata_ids(
    map_path: &std::path::Path,
    target_id: &str,
    item: &JellyfinItem,
) -> Vec<String> {
    let mut ids = crate::jellyfin::sibling_version_ids(target_id, Some(item), &[]);
    let mut push = |id: String| {
        if !id.is_empty() && !ids.iter().any(|existing| existing == &id) {
            ids.push(id);
        }
    };
    push(target_id.to_string());
    if let Ok(Some(primary)) = MapDb::lookup_sibling(map_path, target_id) {
        if let Ok(siblings) = MapDb::sibling_ids(map_path, &primary) {
            for sib in siblings {
                push(sib);
            }
        }
        push(primary);
    }
    if let Ok(siblings) = MapDb::sibling_ids(map_path, target_id) {
        for sib in siblings {
            push(sib);
        }
    }
    ids
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserDataGuardOutcome {
    Applied,
    ProtectedUnsent,
}

pub(crate) async fn apply_userdata_guarded(
    state: &Arc<AppState>,
    videos: &std::path::Path,
    map_path: &std::path::Path,
    target_id: &str,
    item: &JellyfinItem,
    expected_epoch: u64,
) -> Result<UserDataGuardOutcome> {
    let related = related_userdata_ids(map_path, target_id, item);
    let _guard = state.userdata_lock.lock().await;
    let mut alias_in_flight = false;
    let mut alias_unsent = false;
    for id in &related {
        if state.is_local_userdata_in_flight(id).await {
            alias_in_flight = true;
            break;
        }
        if state.has_unsent_local_userdata(id) {
            alias_unsent = true;
        }
    }
    if alias_in_flight || state.userdata_epoch() != expected_epoch {
        return Err(JellyError::Other(format!(
            "delta userdata for {target_id} superseded by local playback"
        )));
    }
    if alias_unsent {
        return Ok(UserDataGuardOutcome::ProtectedUnsent);
    }
    let videos_pb = videos.to_path_buf();
    let map_pb = map_path.to_path_buf();
    let id_owned = target_id.to_string();
    let item_pb = item.clone();
    tokio::task::spawn_blocking(move || {
        apply_item_userdata(&videos_pb, &map_pb, &id_owned, &item_pb)
    })
    .await
    .map_err(|e| JellyError::Other(format!("userdata join: {e}")))??;
    Ok(UserDataGuardOutcome::Applied)
}

async fn ensure_parent_seasons<F, Fut>(
    to_insert: &mut Vec<JellyfinItem>,
    queued_ids: &mut std::collections::HashSet<String>,
    map_path: &std::path::Path,
    mut fetch_item: F,
) -> Result<()>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<JellyfinItem>>,
{
    let mut season_queue: std::collections::VecDeque<String> = to_insert
        .iter()
        .filter(|it| it.item_type == "Episode")
        .filter_map(|it| it.season_id.clone())
        .filter(|sid| {
            !sid.is_empty()
                && !queued_ids.contains(sid)
                && MapDb::lookup(map_path, sid).unwrap_or(None).is_none()
        })
        .collect();
    let mut gone_seasons = std::collections::HashSet::new();
    while let Some(sid) = season_queue.pop_front() {
        if !queued_ids.insert(sid.clone()) {
            continue;
        }
        match fetch_item(sid.clone()).await {
            Ok(season_item) => {
                if season_item.item_type == "Season" {
                    to_insert.push(season_item);
                }
            }
            Err(e) if is_missing_item(&e) => {
                gone_seasons.insert(sid.clone());
                warn!("delta season {sid} returned 404; rechecking dependent episodes");
                let ep_ids: Vec<String> = to_insert
                    .iter()
                    .filter(|it| {
                        it.item_type == "Episode" && it.season_id.as_deref() == Some(sid.as_str())
                    })
                    .map(|it| it.id.clone())
                    .collect();
                let mut vanished = std::collections::HashSet::new();
                for eid in ep_ids {
                    match fetch_item(eid.clone()).await {
                        Ok(refreshed) => {
                            if let Some(new_sid) = refreshed.season_id.as_deref()
                                && !new_sid.is_empty()
                            {
                                if gone_seasons.contains(new_sid) {
                                    return Err(JellyError::Other(format!(
                                        "delta season {new_sid} missing for active episode {eid}"
                                    )));
                                }
                                if !queued_ids.contains(new_sid)
                                    && MapDb::lookup(map_path, new_sid).unwrap_or(None).is_none()
                                {
                                    season_queue.push_back(new_sid.to_string());
                                }
                            }
                            if let Some(slot) = to_insert.iter_mut().find(|it| it.id == eid) {
                                *slot = refreshed;
                            }
                        }
                        Err(e2) if is_missing_item(&e2) => {
                            vanished.insert(eid);
                        }
                        Err(e2) => {
                            return Err(JellyError::Other(format!(
                                "delta episode recheck {eid} failed: {e2}"
                            )));
                        }
                    }
                }
                if !vanished.is_empty() {
                    to_insert.retain(|it| !vanished.contains(&it.id));
                }
            }
            Err(e) => {
                return Err(JellyError::Other(format!("delta season {sid} failed: {e}")));
            }
        }
    }
    Ok(())
}

pub async fn ensure_sibling_map_backfilled(
    client: &JellyfinClient,
    map_path: &std::path::Path,
) -> Result<()> {
    if !map_path.exists() || MapDb::count(map_path).unwrap_or(0) == 0 {
        return Ok(());
    }
    if MapDb::get_meta(map_path, "sibling_map_v")
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
    {
        return Ok(());
    }
    backfill_sibling_map(client, map_path).await
}

/// Backfill `sibling_map` for existing `jellykodi_map.db` databases upgraded from before v0.5.3.
pub async fn backfill_sibling_map(
    client: &JellyfinClient,
    map_path: &std::path::Path,
) -> Result<()> {
    const PAGE: u32 = 500;
    let mut start = 0u32;
    let mut multi_ids = Vec::new();
    loop {
        let env = client
            .items_page(
                "Movie,Episode",
                start,
                PAGE,
                "MediaSourceCount,PrimaryVersionId",
            )
            .await?;
        let n = env.items.len() as u32;
        for it in env.items {
            if it.media_source_count.unwrap_or(0) <= 1 || alternate_primary_id(&it).is_some() {
                continue;
            }
            if MapDb::lookup(map_path, &it.id)?.is_some() {
                multi_ids.push(it.id);
            }
        }
        if n < PAGE {
            break;
        }
        start += PAGE;
    }
    let mut pairs = Vec::new();
    let mut missing = Vec::new();
    for chunk in multi_ids.chunks(50) {
        let fetched = fetch_media_sources_with_retry(client, chunk).await?;
        let mut covered = std::collections::HashSet::new();
        for (primary_id, sources) in fetched {
            covered.insert(primary_id.clone());
            for src in sources {
                if !src.id.is_empty() && src.id != primary_id {
                    pairs.push((src.id, primary_id.clone()));
                }
            }
        }
        for id in chunk {
            if !covered.contains(id) {
                missing.push(id.clone());
            }
        }
    }
    for id in missing {
        match client.get_item(&id).await {
            Err(e) if is_missing_item(&e) => {}
            Ok(item) if alternate_primary_id(&item).is_some() => {}
            Ok(item) if item.media_source_count.is_some_and(|count| count <= 1) => {}
            Ok(item) => {
                let Some(sources) = item
                    .media_sources
                    .clone()
                    .filter(|sources| !sources.is_empty())
                else {
                    return Err(JellyError::Other(format!(
                        "sibling backfill missing media sources for {id}"
                    )));
                };
                for src in sources {
                    if !src.id.is_empty() && src.id != id {
                        pairs.push((src.id, id.clone()));
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    MapDb::upsert_siblings(map_path, &pairs)?;
    MapDb::set_meta(map_path, "sibling_map_v", "1")?;
    info!(
        siblings = pairs.len(),
        "backfilled sibling_map for existing map db"
    );
    Ok(())
}

/// True for Kodi's live database names like `MyVideos149.db`; rejects staging names
/// (`MyVideos149_jellykodi_staging.db`) so an interrupted build is never selected.
fn is_live_myvideos_filename(name: &str) -> bool {
    name.strip_suffix(".db")
        .and_then(|s| s.strip_prefix("MyVideos"))
        .map(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
}

fn myvideos_version(path: &Path) -> Option<u32> {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|name| name.strip_suffix(".db"))
        .and_then(|name| name.strip_prefix("MyVideos"))
        .and_then(|digits| digits.parse::<u32>().ok())
}

/// Locate an existing live MyVideos database for read-only migration work.
/// Unlike [`find_or_create_myvideos_path`], this never fabricates a fallback
/// path and propagates errors from candidates that exist but cannot be
/// inspected (for example a database locked by another writer).
fn find_existing_myvideos_path(db_dir: &Path) -> Result<Option<PathBuf>> {
    if !db_dir.try_exists()? {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(db_dir)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .map(is_live_myvideos_filename)
            .unwrap_or(false)
        {
            candidates.push(path);
        }
    }
    candidates.sort_by_key(|p| myvideos_version(p));
    for p in candidates.iter().rev() {
        let conn = rusqlite::Connection::open(p)?;
        conn.busy_timeout(std::time::Duration::from_secs(1))?;
        match conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='version'",
            [],
            |_| Ok(true),
        ) {
            Ok(_) => return Ok(Some(p.clone())),
            Err(rusqlite::Error::QueryReturnedNoRows) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// Resolve the live MyVideos database for a full sync or rebuild. Uses the
/// strict lookup so a locked/unreadable database stops the sync instead of
/// publishing into a fallback version, and falls back to 149 only when no live
/// database exists.
fn find_or_fallback_myvideos_path(db_dir: &Path) -> Result<PathBuf> {
    if let Some(path) = find_existing_myvideos_path(db_dir)? {
        return Ok(path);
    }
    std::fs::create_dir_all(db_dir)?;
    Ok(db_dir.join("MyVideos149.db"))
}

pub fn find_or_create_myvideos_path(db_dir: &PathBuf) -> Result<PathBuf> {
    std::fs::create_dir_all(db_dir)?;
    let mut candidates: Vec<_> = std::fs::read_dir(db_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(is_live_myvideos_filename)
                .unwrap_or(false)
        })
        .collect();
    candidates.sort_by_key(|p| myvideos_version(p));
    for p in candidates.iter().rev() {
        if let Ok(conn) = rusqlite::Connection::open(p) {
            let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
            let ok: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='version'",
                    [],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if ok {
                return Ok(p.clone());
            }
        }
    }
    Ok(db_dir.join("MyVideos149.db"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_item_points_at_its_primary() {
        let alt = JellyfinItem {
            id: "ep-v2".into(),
            primary_version_id: Some("ep-v1".into()),
            ..Default::default()
        };
        assert_eq!(alternate_primary_id(&alt), Some("ep-v1"));
        let primary = JellyfinItem {
            id: "ep-v1".into(),
            primary_version_id: Some("ep-v1".into()),
            ..Default::default()
        };
        assert_eq!(alternate_primary_id(&primary), None);
    }

    #[test]
    fn multi_version_coverage_requires_every_requested_item() {
        let requested = vec!["a".into(), "b".into()];
        assert!(multi_version_sources_covered(
            &requested,
            &[("a".into(), 2), ("b".into(), 3)]
        ));
        assert!(!multi_version_sources_covered(
            &requested,
            &[("a".into(), 2)]
        ));
        assert!(!multi_version_sources_covered(
            &requested,
            &[("a".into(), 2), ("b".into(), 1)]
        ));
        assert!(multi_version_sources_covered(&[], &[]));
    }

    #[test]
    fn delta_checkpoint_lags_the_queue_publish_delay() {
        let started = chrono::DateTime::parse_from_rfc3339("2026-12-05T12:00:10Z")
            .unwrap()
            .with_timezone(&Utc);
        let saved = chrono::DateTime::parse_from_rfc3339(&delta_checkpoint_at(started, 5)).unwrap();
        assert_eq!(
            saved.timestamp(),
            (started - chrono::Duration::seconds(5)).timestamp()
        );
    }

    #[test]
    fn extreme_publish_delay_does_not_panic_in_checkpoint() {
        let started = chrono::DateTime::parse_from_rfc3339("2026-12-05T12:00:10Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(delta_checkpoint_at(started, i64::MAX), started.to_rfc3339());
        assert_eq!(
            delta_checkpoint_at(started, -1),
            started.to_rfc3339()
        );
    }

    #[test]
    fn vanished_selected_sibling_promotes_one_deferred_copy() {
        let episode = |id: &str| JellyfinItem {
            id: id.into(),
            name: "Episode".into(),
            item_type: "Episode".into(),
            ..Default::default()
        };
        let mut queue = SiblingQueue::default();
        queue.mark_selected("a", &["b".into(), "c".into()]);
        let selected = queue
            .represented("b", &["a".into()])
            .expect("b is deferred behind a");
        queue.defer(selected.clone(), episode("b"));
        queue.defer(selected, episode("c"));

        let promoted = queue
            .promote_one(&std::collections::HashSet::new())
            .expect("b replaces vanished a");
        assert_eq!(promoted.id, "b");
        let mut survived = std::collections::HashSet::new();
        survived.insert(promoted.id);
        assert!(queue.promote_one(&survived).is_none());

        let mut dropped = SiblingQueue::default();
        dropped.mark_selected("a", &["b".into(), "c".into()]);
        dropped.defer("a".into(), episode("b"));
        dropped.defer("a".into(), episode("c"));
        assert_eq!(
            dropped
                .promote_one(&std::collections::HashSet::new())
                .unwrap()
                .id,
            "b"
        );
        assert_eq!(
            dropped
                .promote_one(&std::collections::HashSet::new())
                .unwrap()
                .id,
            "c"
        );
    }

    #[test]
    fn transient_error_classifies_retryable_statuses_only() {
        assert!(is_transient_error(&JellyError::Offline));
        assert!(is_transient_error(&JellyError::Api(
            "503 Service Unavailable".into()
        )));
        assert!(is_transient_error(&JellyError::Api(
            "429 Too Many Requests".into()
        )));
        assert!(is_transient_error(&JellyError::Api(
            "408 Request Timeout".into()
        )));
        assert!(!is_transient_error(&JellyError::Api(
            "404 Not Found".into()
        )));
        assert!(!is_transient_error(&JellyError::Api(
            "400 Bad Request".into()
        )));
        assert!(!is_transient_error(&JellyError::Other(
            "parse failure".into()
        )));
        assert!(is_recoverable_sync_error(&JellyError::Deferred(
            "busy".into()
        )));
        assert!(!is_recoverable_sync_error(&JellyError::RecoveryPending(
            "journal".into()
        )));
    }

    #[test]
    fn sqlite_busy_errors_are_recoverable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("busy.db");
        let holder = rusqlite::Connection::open(&path).unwrap();
        holder
            .execute_batch("CREATE TABLE t (x); BEGIN IMMEDIATE;")
            .unwrap();
        let other = rusqlite::Connection::open(&path).unwrap();
        other
            .busy_timeout(std::time::Duration::from_millis(0))
            .unwrap();
        let err: JellyError = other
            .execute_batch("INSERT INTO t VALUES (1);")
            .unwrap_err()
            .into();
        assert!(is_recoverable_sync_error(&err), "{err}");
        holder.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn startup_server_identity_prefers_probe_then_matching_stored_then_configured() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            server_id: Some("cfg-srv".into()),
            user_id: "u1".into(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        assert_eq!(
            resolve_startup_server_id(&cfg, Some("probe-srv")),
            Some("probe-srv".into())
        );
        assert_eq!(
            resolve_startup_server_id(&cfg, None),
            Some("cfg-srv".into())
        );
        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "stored-srv".into(),
                user_id: "u1".into(),
                server_url: "https://jf.test".into(),
            },
        )
        .unwrap();
        assert_eq!(
            resolve_startup_server_id(&cfg, None),
            Some("cfg-srv".into()),
            "a conflicting configured server ID wins over the stored ID"
        );
        let no_server = Config {
            server_id: None,
            ..cfg.clone()
        };
        assert_eq!(
            resolve_startup_server_id(&no_server, None),
            Some("stored-srv".into())
        );
        let matching = Config {
            server_id: Some("stored-srv".into()),
            ..cfg.clone()
        };
        assert_eq!(
            resolve_startup_server_id(&matching, None),
            Some("stored-srv".into())
        );
        let other_user = Config {
            server_id: None,
            user_id: "u2".into(),
            ..cfg.clone()
        };
        assert_eq!(resolve_startup_server_id(&other_user, None), None);
        assert_eq!(
            resolve_startup_server_id(&cfg, Some("probe-srv")),
            Some("probe-srv".into())
        );
        let no_cfg = Config {
            server_id: None,
            user_id: "u1".into(),
            map_db_path: temp.path().join("missing.db"),
            ..Config::default()
        };
        assert_eq!(resolve_startup_server_id(&no_cfg, None), None);
    }

    #[test]
    fn commit_library_pair_waits_for_map_reader_before_video_swap() {
        let temp = tempfile::tempdir().unwrap();
        let db_dir = temp.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let target = db_dir.join("MyVideos150.db");
        let mut conn = schema::open_fresh_db(&target).unwrap();
        conn.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
            [],
        )
        .unwrap();
        schema::finalize_staging_db(&mut conn).unwrap();
        drop(conn);

        let staging = temp.path().join("staging.db");
        let mut stg = schema::open_fresh_db(&staging).unwrap();
        stg.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
            [],
        )
        .unwrap();
        schema::finalize_staging_db(&mut stg).unwrap();
        drop(stg);

        let map_path = temp.path().join("map.db");
        let map_staging = temp.path().join("map-staging.db");
        std::fs::write(&map_staging, b"staged-map").unwrap();
        let reader = schema::acquire_map_read_guard(&map_path).unwrap();
        let state = Arc::new(AppState::new());
        let (tx, rx) = std::sync::mpsc::channel();
        let target_t = target.clone();
        let staging_t = staging.clone();
        let map_t = map_path.clone();
        let map_staging_t = map_staging.clone();
        let state_t = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            let result = commit_library_pair(
                "waiting-publication",
                &staging_t,
                &target_t,
                &map_staging_t,
                &map_t,
                false,
                &state_t,
            );
            let _ = tx.send(result.is_ok());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(150))
                .is_err(),
            "publication must wait for stop writes holding the map read guard"
        );
        let conn = rusqlite::Connection::open(&target).unwrap();
        let title: String = conn
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Original", "video swap must wait for the map guard");
        drop(conn);
        drop(reader);
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        handle.join().unwrap();
        let conn = rusqlite::Connection::open(&target).unwrap();
        let title: String = conn
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Replacement");
        assert_eq!(std::fs::read(&map_path).unwrap(), b"staged-map");
    }

    #[test]
    fn client_identity_refresh_requires_published_identity() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            user_id: "u1".into(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&Config {
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        })
        .unwrap();
        let state = Arc::new(AppState::new());
        client.adopt_server_identity("old-srv");
        assert!(!sync_client_identity_from_map_blocking(&client, &cfg, &state));
        assert_eq!(client.account_key(), "old-srv|u1");

        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "new-srv".into(),
                user_id: "u1".into(),
                server_url: "https://jf.test".into(),
            },
        )
        .unwrap();
        assert!(sync_client_identity_from_map_blocking(&client, &cfg, &state));
        assert_eq!(client.account_key(), "new-srv|u1");
    }

    #[test]
    fn same_server_resolution_binds_unbound_endpoint_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            user_id: "u1".into(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&Config {
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        })
        .unwrap();
        let endpoint_key = client.account_key();
        let state = Arc::new(AppState::new());
        state.record_admitted_play_session_with_library(
            "ps-1",
            &endpoint_key,
            || None,
            Some("srv-new"),
        );
        state.begin_playback_session("item-1", "ps-1", None);
        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "srv-new".into(),
                user_id: "u1".into(),
                server_url: "https://jf.test".into(),
            },
        )
        .unwrap();
        assert!(sync_client_identity_from_map_blocking(&client, &cfg, &state));
        assert_eq!(
            state.admitted_session_provenance("ps-1"),
            Some((endpoint_key, Some("srv-new".into())))
        );
        assert_eq!(
            state.active_playback_server_id("item-1", "ps-1"),
            Some(Some("srv-new".into()))
        );
        assert!(verify_endpoint_session_binding(&map_path, "srv-new", "ps-1"));
    }

    #[tokio::test]
    async fn ipc_recovery_full_sync_keeps_fence_without_server_identity() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let public_requests = Arc::new(AtomicUsize::new(0));
        let server_public_requests = Arc::clone(&public_requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if path.contains("/System/Info/Public") {
                    server_public_requests.fetch_add(1, Ordering::SeqCst);
                    r#"{"Id":""}"#.to_string()
                } else {
                    r#"{"Items":[]}"#.to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let identity = LibraryIdentity {
            server_id: "srv-old".into(),
            user_id: "u1".into(),
            server_url: "http://old.test".into(),
        };
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            0,
            &[],
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("kodi"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = Arc::new(AppState::new());
        state.set_library_transition_pending(true);
        state.request_resync();
        let maintenance = tokio::spawn(run_ipc_maintenance(
            client.clone(),
            cfg.clone(),
            Arc::clone(&state),
        ));
        let start_checks = IPC_FENCE_CHECKS.load(Ordering::SeqCst);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline
            && (state.last_full_sync.read().await.is_none()
                || IPC_FENCE_CHECKS.load(Ordering::SeqCst) == start_checks)
        {
            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
        }
        assert!(
            state.last_full_sync.read().await.is_some(),
            "recovery full sync must complete"
        );
        assert!(
            IPC_FENCE_CHECKS.load(Ordering::SeqCst) > start_checks,
            "post-sync identity check must complete"
        );
        assert!(
            state.library_transition_pending(),
            "fence must stay without a verified server identity"
        );
        assert_eq!(
            MapDb::library_identity(&map_path)
                .unwrap()
                .unwrap()
                .server_id,
            "srv-old"
        );
        state.request_shutdown();
        maintenance.abort();
    }

    #[tokio::test]
    async fn ordinary_full_sync_fences_identity_change_discovered_by_probe() {
        let mock = crate::testutil::spawn_mock();
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            0,
            &[],
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &LibraryIdentity {
                server_id: "old-srv".into(),
                user_id: "u1".into(),
                server_url: mock.base.clone(),
            },
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().to_path_buf(),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = Arc::new(AppState::new());
        full_sync(&client, &cfg, &state).await.unwrap();
        assert!(state.library_transition_pending());
        assert_eq!(
            state.transition_identity_server_id().as_deref(),
            Some("mock-server")
        );
    }

    #[tokio::test]
    async fn recovery_preserves_full_sync_requirement_when_journal_sync_fails() {
        let mock = crate::testutil::spawn_mock();
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let journal_path = publication_journal_path(&map_path);
        {
            let conn = schema::open_fresh_db(&target).unwrap();
            conn.execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Old')",
                [],
            )
            .unwrap();
        }
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            0,
            &[],
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &LibraryIdentity {
                server_id: "mock-server".into(),
                user_id: "u1".into(),
                server_url: mock.base.clone(),
            },
        )
        .unwrap();
        let open_conn = rusqlite::Connection::open(&target).unwrap();
        let journal = PublicationJournal {
            publication_id: "first".into(),
            phase: PublicationPhase::Prepared,
            target_video: target.clone(),
            staging_video: temp.path().join("staging.db"),
            target_map: map_path.clone(),
            staging_map: temp.path().join("map-staging.db"),
            backup: temp.path().join("backup.db"),
            target_existed: false,
            backup_created: false,
        };
        write_publication_journal(&journal_path, &journal).unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().to_path_buf(),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        {
            let _guard = FailParentDirSync::arm(temp.path());
            assert!(recover_unfinished_publication(&cfg).is_err());
        }
        assert!(!journal_path.exists());
        drop(open_conn);
        assert_eq!(
            MapDb::get_meta(&map_path, "needs_full_sync")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert!(
            recover_unfinished_publication(&cfg).unwrap(),
            "the full sync requirement must survive the failed journal sync"
        );
        let conn = rusqlite::Connection::open(&target).unwrap();
        let movies: i64 = conn
            .query_row("SELECT COUNT(*) FROM movie", [], |row| row.get(0))
            .unwrap();
        assert_eq!(movies, 0);
        drop(conn);
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = Arc::new(AppState::new());
        full_sync(&client, &cfg, &state).await.unwrap();
        assert_eq!(
            MapDb::get_meta(&map_path, "needs_full_sync")
                .unwrap()
                .as_deref(),
            Some("0"),
            "a successful recovery full sync clears the requirement"
        );
    }

    #[tokio::test]
    async fn ipc_maintenance_retries_journal_dir_sync_before_clearing_fence() {
        let mock = crate::testutil::spawn_mock();
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "mock-server".into(),
                user_id: "u1".into(),
                server_url: mock.base.clone(),
            },
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().to_path_buf(),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path,
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = Arc::new(AppState::new());
        state.set_library_transition_pending(true);
        state.set_publication_recovery_pending(true);
        FAIL_PARENT_DIR_SYNC_GLOBAL
            .lock()
            .unwrap()
            .push(temp.path().to_path_buf());
        let maintenance = tokio::spawn(run_ipc_maintenance(
            client.clone(),
            cfg.clone(),
            Arc::clone(&state),
        ));
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        assert!(
            state.library_transition_pending(),
            "fence must stay while the missing-journal sync fails"
        );
        assert!(state.publication_recovery_pending());
        FAIL_PARENT_DIR_SYNC_GLOBAL.lock().unwrap().clear();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && state.library_transition_pending() {
            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
        }
        assert!(
            !state.library_transition_pending(),
            "fence must clear after the durable recovery retry succeeds"
        );
        state.request_shutdown();
        maintenance.abort();
    }

    #[tokio::test]
    async fn ipc_maintenance_fences_recovery_dir_sync_failure_without_prior_fence() {
        let mock = crate::testutil::spawn_mock();
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "mock-server".into(),
                user_id: "u1".into(),
                server_url: mock.base.clone(),
            },
        )
        .unwrap();
        let video_dir = temp.path().join("video");
        std::fs::create_dir_all(&video_dir).unwrap();
        let journal_path = publication_journal_path(&map_path);
        write_publication_journal(
            &journal_path,
            &PublicationJournal {
                publication_id: "ipc-recover".into(),
                phase: PublicationPhase::Prepared,
                target_video: video_dir.join("MyVideos150.db"),
                staging_video: temp.path().join("staging.db"),
                target_map: map_path.clone(),
                staging_map: temp.path().join("map-staging.db"),
                backup: temp.path().join("backup.db"),
                target_existed: false,
                backup_created: false,
            },
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: video_dir,
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path,
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = Arc::new(AppState::new());
        FAIL_PARENT_DIR_SYNC_GLOBAL
            .lock()
            .unwrap()
            .push(temp.path().to_path_buf());
        let maintenance = tokio::spawn(run_ipc_maintenance(
            client.clone(),
            cfg.clone(),
            Arc::clone(&state),
        ));
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && journal_path.exists() {
            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
        }
        assert!(!journal_path.exists(), "journal must be unlinked");
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        assert!(
            state.library_transition_pending(),
            "fence must be raised when recovery durability fails without a prior fence"
        );
        assert!(state.publication_recovery_pending());
        FAIL_PARENT_DIR_SYNC_GLOBAL.lock().unwrap().clear();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && state.library_transition_pending() {
            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
        }
        assert!(
            !state.library_transition_pending(),
            "fence must clear after the recovery retry succeeds"
        );
        state.request_shutdown();
        maintenance.abort();
    }

    #[tokio::test]
    async fn ipc_fence_stays_when_recovery_has_no_server_identity() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = r#"{"Id":""}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "srv-old".into(),
                user_id: "u1".into(),
                server_url: "http://old.test".into(),
            },
        )
        .unwrap();
        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = Arc::new(AppState::new());
        state.set_library_transition_pending(true);
        assert!(!try_clear_ipc_fence(&client, &cfg, &state).await);
        assert!(
            state.library_transition_pending(),
            "fence must stay when the current server identity is not verified"
        );
        assert_eq!(
            MapDb::library_identity(&map_path)
                .unwrap()
                .unwrap()
                .server_id,
            "srv-old"
        );
    }

    #[test]
    fn sync_bind_ignores_session_admitted_by_different_server() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            user_id: "u1".into(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&Config {
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        })
        .unwrap();
        let endpoint_key = client.account_key();
        let state = Arc::new(AppState::new());
        state.record_admitted_play_session_with_library(
            "ps-a",
            &endpoint_key,
            || None,
            Some("srv-a"),
        );
        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "srv-b".into(),
                user_id: "u1".into(),
                server_url: "https://jf.test".into(),
            },
        )
        .unwrap();
        assert!(sync_client_identity_from_map_blocking(&client, &cfg, &state));
        assert_eq!(
            state.admitted_session_provenance("ps-a"),
            Some((endpoint_key.clone(), None)),
            "a session admitted by another server must stay unbound"
        );
        assert!(!verify_endpoint_session_binding(
            &map_path, "srv-b", "ps-a"
        ));
    }

    #[test]
    fn new_library_does_not_inherit_previous_endpoint_session_binding() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            user_id: "u1".into(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&Config {
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        })
        .unwrap();
        MapDb::set_library_identity(
            &map_path,
            &LibraryIdentity {
                server_id: "srv-b".into(),
                user_id: "u1".into(),
                server_url: "https://jf.test".into(),
            },
        )
        .unwrap();
        MapDb::set_meta(
            &map_path,
            "endpoint_session_bindings",
            r#"{"server_id":"srv-a","sessions":["ps-old"]}"#,
        )
        .unwrap();
        let state = Arc::new(AppState::new());
        assert!(sync_client_identity_from_map_blocking(&client, &cfg, &state));
        assert!(
            !verify_endpoint_session_binding(&map_path, "srv-b", "ps-old"),
            "a session bound to the previous library must not become valid for the replacement"
        );
    }

    #[test]
    fn rebuild_request_after_finish_check_is_not_erased() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::set_meta(&map_path, "server_url", "https://jf.test").unwrap();
        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let (checked_tx, checked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let cfg_for_finish = cfg.clone();
        let finish = std::thread::spawn(move || {
            FINISH_MARKER_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    let _ = checked_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
                }));
            });
            let result = finish_rebuild_markers_blocking(&cfg_for_finish, None);
            FINISH_MARKER_HOOK.with(|slot| *slot.borrow_mut() = None);
            result
        });
        checked_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let map_for_mark = map_path.clone();
        let mark = std::thread::spawn(move || {
            let _lock = schema::acquire_map_swap_lock(&map_for_mark).unwrap();
            MapDb::set_meta(&map_for_mark, "force_rebuild", "1").unwrap();
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        release_tx.send(()).unwrap();
        assert_eq!(finish.join().unwrap(), Some(false));
        mark.join().unwrap();
        assert_eq!(
            MapDb::get_meta(&map_path, "force_rebuild")
                .unwrap()
                .as_deref(),
            Some("1"),
            "a request blocked on the swap lock must land after the finish clear"
        );
    }

    #[test]
    fn finish_rebuild_markers_keeps_newer_request_for_followup_restart() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::set_meta(&map_path, "force_rebuild", "req-new").unwrap();
        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        assert_eq!(finish_rebuild_markers_blocking(&cfg, Some("req-old")), Some(true));
        assert_eq!(
            MapDb::get_meta(&map_path, "force_rebuild")
                .unwrap()
                .as_deref(),
            Some("req-new"),
            "a follow-up request must survive a restart before its rebuild"
        );
    }

    #[test]
    fn finish_rebuild_markers_defers_clear_on_marker_read_failure() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let conn = rusqlite::Connection::open(&map_path).unwrap();
        conn.execute_batch("CREATE TABLE meta (k TEXT);").unwrap();
        drop(conn);
        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        assert_eq!(
            finish_rebuild_markers_blocking(&cfg, Some("req-a")),
            None,
            "a marker read failure must not clear or acknowledge the request"
        );
        assert!(
            force_rebuild_marker_token(&cfg).is_err(),
            "the map must remain untouched after a deferred clear"
        );
    }

    #[test]
    fn rebuild_request_taken_before_restart_stays_durable() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        MapDb::set_meta(&map_path, "force_rebuild", "req-a").unwrap();
        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        assert_eq!(take_force_rebuild_marker_blocking(&cfg).as_deref(), Some("req-a"));
        assert!(
            force_rebuild_marker_requested(&cfg),
            "a taken request must remain visible to a restart before publication"
        );
        assert_eq!(
            MapDb::get_meta(&map_path, "force_rebuild")
                .unwrap()
                .as_deref(),
            Some("req-a")
        );

        MapDb::set_meta(&map_path, "force_rebuild", "req-b").unwrap();
        assert_eq!(finish_rebuild_markers_blocking(&cfg, Some("req-a")), Some(true));
        assert_eq!(
            MapDb::get_meta(&map_path, "force_rebuild")
                .unwrap()
                .as_deref(),
            Some("req-b"),
            "a later request must be distinguished from the in-flight one"
        );
        assert_eq!(finish_rebuild_markers_blocking(&cfg, Some("req-b")), Some(false));
        assert_eq!(
            MapDb::get_meta(&map_path, "force_rebuild")
                .unwrap()
                .as_deref(),
            Some("0")
        );
    }

    #[test]
    fn live_db_filename_accepts_only_numeric_myvideos() {
        assert!(is_live_myvideos_filename("MyVideos149.db"));
        assert!(is_live_myvideos_filename("MyVideos150.db"));
        assert!(!is_live_myvideos_filename(
            "MyVideos149_jellykodi_staging.db"
        ));
        assert!(!is_live_myvideos_filename("MyVideos.db"));
        assert!(!is_live_myvideos_filename("MyVideos149.db-wal"));
        assert!(!is_live_myvideos_filename("jellykodi_map.db"));
    }

    #[test]
    fn myvideos_candidates_sort_by_numeric_version() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["MyVideos99.db", "MyVideos150.db"] {
            let path = temp.path().join(name);
            let mut conn = schema::open_fresh_db(&path).unwrap();
            schema::finalize_staging_db(&mut conn).unwrap();
        }
        assert_eq!(
            find_existing_myvideos_path(temp.path()).unwrap(),
            Some(temp.path().join("MyVideos150.db"))
        );
        assert_eq!(
            find_or_create_myvideos_path(&temp.path().to_path_buf()).unwrap(),
            temp.path().join("MyVideos150.db")
        );
    }

    #[test]
    fn strict_myvideos_lookup_falls_back_only_when_no_live_db_exists() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            find_or_fallback_myvideos_path(temp.path()).unwrap(),
            temp.path().join("MyVideos149.db")
        );
        let db = temp.path().join("MyVideos150.db");
        let mut conn = schema::open_fresh_db(&db).unwrap();
        schema::finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        assert_eq!(find_or_fallback_myvideos_path(temp.path()).unwrap(), db);
        let holder = rusqlite::Connection::open(&db).unwrap();
        holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(find_or_fallback_myvideos_path(temp.path()).is_err());
        holder.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn find_or_create_myvideos_path_recovers_hot_journal() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let db = src.join("MyVideos150.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA cache_size=1;
             CREATE TABLE version (idVersion INTEGER, iCompressCount INTEGER);
             INSERT INTO version VALUES (150, 0);
             CREATE TABLE filler (id INTEGER PRIMARY KEY, payload TEXT);",
        )
        .unwrap();
        for _ in 0..400 {
            conn.execute(
                "INSERT INTO filler(payload) VALUES (?1)",
                rusqlite::params!["a".repeat(200)],
            )
            .unwrap();
        }
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        for i in 1..=400 {
            conn.execute(
                "UPDATE filler SET payload=?1 WHERE id=?2",
                rusqlite::params!["b".repeat(300), i],
            )
            .unwrap();
        }
        let journal = src.join("MyVideos150.db-journal");
        assert!(journal.exists());
        std::fs::copy(&db, dst.join("MyVideos150.db")).unwrap();
        std::fs::copy(&journal, dst.join("MyVideos150.db-journal")).unwrap();
        drop(conn);

        let found = find_or_create_myvideos_path(&dst).unwrap();
        assert_eq!(
            found.file_name().and_then(|n| n.to_str()),
            Some("MyVideos150.db")
        );
    }

    #[test]
    fn staging_cleanup_removes_partial_file_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("MyVideos150_jellykodi_staging.db");
        std::fs::write(&staging, b"partial").unwrap();
        {
            let _guard = StagingCleanup::create(staging.clone()).unwrap();
            assert!(staging.exists());
        }
        assert!(!staging.exists());
        assert!(!staging_lock_path(&staging).exists());
    }

    #[test]
    fn staging_cleanup_only_removes_its_own_file() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("MyVideos150_jellykodi_staging_1.db");
        let second = temp.path().join("MyVideos150_jellykodi_staging_2.db");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        {
            let _guard = StagingCleanup::create(first.clone()).unwrap();
        }
        assert!(!first.exists());
        assert!(second.exists());
    }

    #[test]
    fn reclaim_removes_abandoned_staging_and_preserves_live() {
        let temp = tempfile::tempdir().unwrap();
        let abandoned = staging_db_path(temp.path(), "MyVideos150");
        let abandoned_lock = staging_lock_path(&abandoned);
        std::fs::write(&abandoned, b"partial").unwrap();
        std::fs::write(&abandoned_lock, b"").unwrap();

        let live = staging_db_path(temp.path(), "MyVideos150");
        let live_guard = StagingCleanup::create(live.clone()).unwrap();
        std::fs::write(&live, b"live").unwrap();

        reclaim_abandoned_staging_files(temp.path(), "MyVideos150");

        assert!(!abandoned.exists());
        assert!(!abandoned_lock.exists());
        assert!(live.exists());
        assert!(staging_lock_path(&live).exists());

        drop(live_guard);
        assert!(!live.exists());
        assert!(!staging_lock_path(&live).exists());
    }

    #[test]
    fn staging_db_paths_are_unique_and_not_live_names() {
        let temp = tempfile::tempdir().unwrap();
        let first = staging_db_path(temp.path(), "MyVideos150");
        let second = staging_db_path(temp.path(), "MyVideos150");
        assert_ne!(first, second);
        let name = first.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("MyVideos150_jellykodi_staging_"));
        assert!(!is_live_myvideos_filename(name));
    }

    #[test]
    fn swap_lock_is_exclusive_until_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("jellykodi_swap.lock");
        let first = acquire_swap_lock(&lock_path).unwrap();
        let probe = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        assert!(probe.try_lock().is_err());
        drop(probe);
        drop(first);
        let _second = acquire_swap_lock(&lock_path).unwrap();
    }

    #[tokio::test]
    async fn run_sync_workers_exits_before_startup_work_when_shutting_down() {
        let mock = crate::testutil::spawn_mock();
        let (client, state) = crate::testutil::client_and_state(&mock);
        let temp = tempfile::tempdir().unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: temp.path().join("map.db"),
            ..Config::default()
        };
        state.request_shutdown();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            run_sync_workers(client, cfg, state),
        )
        .await
        .expect("shutdown-requested worker must exit immediately");
        assert!(
            mock.paths().is_empty(),
            "worker must not hit the server after shutdown: {:?}",
            mock.paths()
        );
    }

    #[tokio::test]
    async fn full_sync_refuses_to_start_after_shutdown() {
        let mock = crate::testutil::spawn_mock();
        let (client, state) = crate::testutil::client_and_state(&mock);
        let temp = tempfile::tempdir().unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: temp.path().join("map.db"),
            ..Config::default()
        };
        state.request_shutdown();
        let err = full_sync(&client, &cfg, &state).await.unwrap_err();
        assert!(matches!(err, JellyError::Cancelled));
        assert!(state.is_cancelled());
        assert!(mock.paths().is_empty());
    }

    #[test]
    fn staging_cleanup_removes_wal_shm_journal_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("MyVideos150_jellykodi_staging.db");
        let wal = temp.path().join("MyVideos150_jellykodi_staging.db-wal");
        let shm = temp.path().join("MyVideos150_jellykodi_staging.db-shm");
        let journal = temp.path().join("MyVideos150_jellykodi_staging.db-journal");
        for p in [&staging, &wal, &shm, &journal] {
            std::fs::write(p, b"partial").unwrap();
        }
        {
            let _guard = StagingCleanup::create(staging.clone()).unwrap();
            for p in [&staging, &wal, &shm, &journal] {
                assert!(p.exists());
            }
        }
        for p in [&staging, &wal, &shm, &journal] {
            assert!(!p.exists(), "expected {} to be removed", p.display());
        }
    }

    #[test]
    fn distinct_map_item_count_dedupes_ids() {
        let entry = |id: &str| schema::MapEntry {
            jellyfin_id: id.into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        };
        assert_eq!(distinct_map_item_count(&[]), 0);
        assert_eq!(
            distinct_map_item_count(&[entry("a"), entry("b"), entry("a")]),
            2
        );
    }

    #[test]
    fn abort_swap_only_when_populated_library_shrinks_past_half() {
        assert!(!should_abort_swap(0, 0), "first sync never aborts");
        assert!(!should_abort_swap(0, 500), "first sync never aborts");
        assert!(should_abort_swap(1000, 499), "more than half gone");
        assert!(!should_abort_swap(1000, 500), "exactly half is allowed");
        assert!(!should_abort_swap(1000, 1500), "growth is fine");
        assert!(
            !should_abort_swap_for_rebuild(1000, 10, true),
            "a confirmed rebuild must not be blocked by shrink protection"
        );
        assert!(
            should_abort_swap_for_rebuild(1000, 10, false),
            "an unconfirmed identity change must still pass the shrink check"
        );
    }

    #[tokio::test]
    async fn ensure_parent_seasons_fetches_reassigned_season_and_errors_if_missing() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");

        // Case 1: episode moves from 404 old-season to valid new-season.
        let mut to_insert = vec![JellyfinItem {
            id: "ep1".into(),
            name: "Ep 1".into(),
            item_type: "Episode".into(),
            season_id: Some("old-season".into()),
            ..Default::default()
        }];
        let mut queued = std::collections::HashSet::from(["ep1".to_string()]);
        ensure_parent_seasons(&mut to_insert, &mut queued, &map_path, |id| async move {
            match id.as_str() {
                "old-season" => Err(JellyError::Api("404 Not Found".into())),
                "ep1" => Ok(JellyfinItem {
                    id: "ep1".into(),
                    name: "Ep 1".into(),
                    item_type: "Episode".into(),
                    season_id: Some("new-season".into()),
                    ..Default::default()
                }),
                "new-season" => Ok(JellyfinItem {
                    id: "new-season".into(),
                    name: "Season 2".into(),
                    item_type: "Season".into(),
                    ..Default::default()
                }),
                other => Err(JellyError::Api(format!("unexpected {other}"))),
            }
        })
        .await
        .unwrap();
        assert_eq!(to_insert.len(), 2);
        assert!(to_insert.iter().any(|it| it.id == "new-season"));
        assert_eq!(to_insert[0].season_id.as_deref(), Some("new-season"));

        // Case 2: episode moves to a new season that also returns 404 -> must error.
        let mut to_insert_err = vec![JellyfinItem {
            id: "ep2".into(),
            name: "Ep 2".into(),
            item_type: "Episode".into(),
            season_id: Some("old-season".into()),
            ..Default::default()
        }];
        let mut queued_err = std::collections::HashSet::from(["ep2".to_string()]);
        let res = ensure_parent_seasons(
            &mut to_insert_err,
            &mut queued_err,
            &map_path,
            |id| async move {
                match id.as_str() {
                    "old-season" | "missing-new-season" => {
                        Err(JellyError::Api("404 Not Found".into()))
                    }
                    "ep2" => Ok(JellyfinItem {
                        id: "ep2".into(),
                        name: "Ep 2".into(),
                        item_type: "Episode".into(),
                        season_id: Some("missing-new-season".into()),
                        ..Default::default()
                    }),
                    other => Err(JellyError::Api(format!("unexpected {other}"))),
                }
            },
        )
        .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn apply_userdata_guarded_rejects_stale_sibling_snapshot_and_allows_clean_unwatch() {
        let temp = tempfile::tempdir().unwrap();
        let videos = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();
        let state = AppState::new();

        let mut conn = schema::open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let ep = JellyfinItem {
            id: "sib-1".into(),
            name: "Ep".into(),
            item_type: "Episode".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(1),
                played: true,
                position_ticks: Some(0),
                last_played: Some("2026-12-05T11:00:00Z".into()),
            }),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[ep], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-05T10:00:00Z").unwrap();
        drop(conn);

        let stale_unwatched = JellyfinItem {
            id: "sib-2".into(),
            name: "Ep".into(),
            item_type: "Episode".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(0),
                played: false,
                position_ticks: Some(0),
                last_played: None,
            }),
            ..Default::default()
        };

        // Case 1: delta captured epoch before IPC completed on mapped sibling sib-1 -> rejected.
        let epoch_before = state.userdata_epoch();
        state.begin_local_userdata("sib-1").await;
        assert!(
            apply_userdata_guarded(
                &state,
                &videos,
                &map_path,
                "sib-1",
                &stale_unwatched,
                epoch_before
            )
            .await
            .is_err()
        );
        {
            let _guard = state.userdata_lock.lock().await;
            state.end_local_userdata_locked("sib-1").await;
        }
        assert!(
            apply_userdata_guarded(
                &state,
                &videos,
                &map_path,
                "sib-1",
                &stale_unwatched,
                epoch_before
            )
            .await
            .is_err()
        );

        let conn = rusqlite::Connection::open(&videos).unwrap();
        let play_count: Option<i64> = conn
            .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            play_count,
            Some(1),
            "stale sibling snapshot must not clear watched state"
        );
        drop(conn);

        // Case 2: fresh epoch with no intervening local mutation -> intentional unwatch succeeds.
        let fresh_epoch = state.userdata_epoch();
        apply_userdata_guarded(
            &state,
            &videos,
            &map_path,
            "sib-1",
            &stale_unwatched,
            fresh_epoch,
        )
        .await
        .unwrap();
        let conn = rusqlite::Connection::open(&videos).unwrap();
        let play_count_after: Option<i64> = conn
            .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(play_count_after, None);
    }

    #[tokio::test]
    async fn ipc_and_delta_write_orders_and_queued_insert_race_are_safe() {
        let temp = tempfile::tempdir().unwrap();
        let db_dir = temp.path().to_path_buf();
        let videos = db_dir.join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();
        let state = AppState::new();

        let mut conn = schema::open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let movie = JellyfinItem {
            id: "m1".into(),
            name: "Movie 1".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[movie], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-05T10:00:00Z").unwrap();
        drop(conn);

        let watched_snap = JellyfinItem {
            id: "m1".into(),
            name: "Movie 1".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(1),
                played: true,
                position_ticks: Some(0),
                last_played: Some("2026-12-05T11:00:00Z".into()),
            }),
            ..Default::default()
        };

        // Write Order A: delta writes watched=1 first, then IPC stop (stopped_ok=true, get_item=None) runs.
        let ep_a = state.userdata_epoch();
        apply_userdata_guarded(&state, &videos, &map_path, "m1", &watched_snap, ep_a)
            .await
            .unwrap();
        crate::ipc::apply_stop_local_update(crate::ipc::StopLocalUpdate {
            kodi_db_dir: &db_dir,
            map_db_path: &map_path,
            item_id: "m1",
            pos: 950.0,
            duration: 1000.0,
            stopped_ok: true,
            fetched_item: None,
            admitted_account_key: "",
            admitted_library_server_id: None,
        })
        .await;
        let conn = rusqlite::Connection::open(&videos).unwrap();
        let count_a: Option<i64> = conn
            .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count_a,
            Some(1),
            "delta-first then IPC post-report must not double-count"
        );
        drop(conn);

        // Write Order B: delta captures epoch, IPC completes playback, then stale unwatched delta arrives.
        let ep_b = state.userdata_epoch();
        state.begin_local_userdata("m1").await;
        crate::ipc::apply_stop_local_update(crate::ipc::StopLocalUpdate {
            kodi_db_dir: &db_dir,
            map_db_path: &map_path,
            item_id: "m1",
            pos: 950.0,
            duration: 1000.0,
            stopped_ok: true,
            fetched_item: Some(watched_snap.clone()),
            admitted_account_key: "",
            admitted_library_server_id: None,
        })
        .await;
        {
            let _guard = state.userdata_lock.lock().await;
            state.end_local_userdata_locked("m1").await;
        }
        let stale_unwatched = JellyfinItem {
            id: "m1".into(),
            name: "Movie 1".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(0),
                played: false,
                position_ticks: Some(0),
                last_played: None,
            }),
            ..Default::default()
        };
        assert!(
            apply_userdata_guarded(&state, &videos, &map_path, "m1", &stale_unwatched, ep_b)
                .await
                .is_err()
        );

        // Queued-insertion race: unmapped item queued at batch_epoch, local playback intervenes before insert.
        let batch_epoch = state.userdata_epoch();
        let new_movie = JellyfinItem {
            id: "m-new".into(),
            name: "New Movie".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            user_data: Some(crate::jellyfin::types::UserData {
                play_count: Some(0),
                played: false,
                position_ticks: Some(0),
                last_played: None,
            }),
            ..Default::default()
        };
        state.begin_local_userdata("m-new").await;
        {
            let _guard = state.userdata_lock.lock().await;
            state.end_local_userdata_locked("m-new").await;
        }
        assert!(
            insert_live_items_guarded(
                &state,
                &videos,
                &map_path,
                &client,
                &[new_movie],
                0,
                batch_epoch
            )
            .await
            .is_err()
        );
        assert!(MapDb::lookup(&map_path, "m-new").unwrap().is_none());

        // Playback of a different title must not reject an unrelated queued insert.
        let other_epoch = state.userdata_epoch();
        state.begin_local_userdata("someone-else").await;
        {
            let _guard = state.userdata_lock.lock().await;
            state.end_local_userdata_locked("someone-else").await;
        }
        let unrelated = JellyfinItem {
            id: "m-other".into(),
            name: "Other Movie".into(),
            item_type: "Movie".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            ..Default::default()
        };
        insert_live_items_guarded(
            &state,
            &videos,
            &map_path,
            &client,
            &[unrelated],
            0,
            other_epoch,
        )
        .await
        .unwrap();
        assert!(MapDb::lookup(&map_path, "m-other").unwrap().is_some());
    }

    #[tokio::test]
    async fn full_ipc_and_delta_sibling_interleaving_preserves_watched_state() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp = tempfile::tempdir().unwrap();
        let db_dir = temp.path().to_path_buf();
        let videos = db_dir.join("MyVideos150.db");
        let map_path = temp.path().join("map.db");

        // Spin up a local mock Jellyfin HTTP server.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let played_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let played_srv = std::sync::Arc::clone(&played_flag);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let played_req = std::sync::Arc::clone(&played_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.starts_with("POST /Sessions/Playing/Stopped") {
                        played_req.store(true, std::sync::atomic::Ordering::SeqCst);
                        "{}".to_string()
                    } else if first_line.contains("/Items/sib-alt") {
                        let is_played = played_req.load(std::sync::atomic::Ordering::SeqCst);
                        serde_json::json!({
                            "Id": "sib-alt",
                            "Name": "Episode 1",
                            "Type": "Episode",
                            "RunTimeTicks": 10_000_000_000i64,
                            "MediaSources": [
                                {"Id": "sib-primary", "Name": "2160p"},
                                {"Id": "sib-alt", "Name": "1080p"}
                            ],
                            "UserData": {
                                "Played": is_played,
                                "PlayCount": if is_played { 1 } else { 0 },
                                "PlaybackPositionTicks": 0
                            }
                        })
                        .to_string()
                    } else if first_line.contains("/Items/sib-primary") {
                        let is_played = played_req.load(std::sync::atomic::Ordering::SeqCst);
                        serde_json::json!({
                            "Id": "sib-primary",
                            "Name": "Episode 1",
                            "Type": "Episode",
                            "RunTimeTicks": 10_000_000_000i64,
                            "MediaSources": [
                                {"Id": "sib-primary", "Name": "2160p"},
                                {"Id": "sib-alt", "Name": "1080p"}
                            ],
                            "UserData": {
                                "Played": is_played,
                                "PlayCount": if is_played { 1 } else { 0 },
                                "PlaybackPositionTicks": 0
                            }
                        })
                        .to_string()
                    } else {
                        "{}".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: db_dir.clone(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        *state.library_paths.write().await = Some(crate::state::LibraryPaths {
            kodi_db_dir: db_dir.clone(),
            map_db_path: map_path.clone(),
        });

        let mut conn = schema::open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let ep = JellyfinItem {
            id: "sib-primary".into(),
            name: "Episode 1".into(),
            item_type: "Episode".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[ep], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-05T10:00:00Z").unwrap();
        drop(conn);

        // 1. IPC stop event for unmapped source sibling sib-alt updates mapped sib-primary.
        let ev = serde_json::json!({
            "event": "ended",
            "item_id": "sib-alt",
            "media_source_id": "sib-alt",
            "play_session_id": "s1",
            "pos": 950.0,
            "duration": 1000.0
        })
        .to_string();
        crate::ipc::handle_event(&ev, &client, &state)
            .await
            .unwrap();

        // Wait for the spawned IPC stop task to finish updating MyVideos.
        let mut count = None;
        for _ in 0..40 {
            if !state.has_any_in_flight_userdata().await {
                let conn = rusqlite::Connection::open(&videos).unwrap();
                count = conn
                    .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
                    .unwrap();
                if count == Some(1) {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(
            count,
            Some(1),
            "IPC stop on unmapped sib-alt must mark mapped sib-primary watched"
        );

        // 2. Now run full apply_kodisync on sib-alt; it refreshes sib-primary and stays idempotent at 1.
        let delta_items = vec![crate::jellyfin::types::KodiSyncQueueItem {
            item_id: Some("sib-alt".into()),
            item_type: Some("Episode".into()),
            change_type: Some("Updated".into()),
        }];
        let structural = apply_kodisync(&client, &cfg, &state, &delta_items)
            .await
            .unwrap();
        assert!(
            !structural,
            "a userdata-only update must stay in UserData scope"
        );
        let conn = rusqlite::Connection::open(&videos).unwrap();
        let count_after_delta: Option<i64> = conn
            .query_row("SELECT playCount FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count_after_delta, Some(1));

        server_task.abort();
    }

    #[tokio::test]
    async fn forced_mid_delta_interleaving_and_failed_fetch_fallback_on_unmapped_sibling() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp = tempfile::tempdir().unwrap();
        let db_dir = temp.path().to_path_buf();
        let videos = db_dir.join("MyVideos150.db");
        let map_path = temp.path().join("map.db");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let primary_fetched = std::sync::Arc::new(tokio::sync::Notify::new());
        let allow_primary_reply = std::sync::Arc::new(tokio::sync::Notify::new());
        let fail_get_item = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let played_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let pf_srv = std::sync::Arc::clone(&primary_fetched);
        let apr_srv = std::sync::Arc::clone(&allow_primary_reply);
        let fgi_srv = std::sync::Arc::clone(&fail_get_item);
        let played_srv = std::sync::Arc::clone(&played_flag);
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let pf = std::sync::Arc::clone(&pf_srv);
                let apr = std::sync::Arc::clone(&apr_srv);
                let fgi = std::sync::Arc::clone(&fgi_srv);
                let played = std::sync::Arc::clone(&played_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    loop {
                        let mut tmp = [0u8; 1024];
                        let n = match tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            sock.read(&mut tmp),
                        )
                        .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                            Ok(Ok(n)) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("POST /Sessions/Playing/Stopped") {
                        played.store(true, std::sync::atomic::Ordering::SeqCst);
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if fgi.load(std::sync::atomic::Ordering::SeqCst) {
                        let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if first_line.contains("/Items/sib-primary") {
                        // Signal that delta fetched sib-primary (unwatched), then wait until IPC completes.
                        pf.notify_one();
                        apr.notified().await;
                    }
                    let body = serde_json::json!({
                        "Id": if first_line.contains("/Items/sib-alt") { "sib-alt" } else { "sib-primary" },
                        "Name": "Episode 1",
                        "Type": "Episode",
                        "RunTimeTicks": 10_000_000_000i64,
                        "MediaSources": [
                            {"Id": "sib-primary", "Name": "2160p"},
                            {"Id": "sib-alt", "Name": "1080p"}
                        ],
                        "UserData": {
                            "Played": false,
                            "PlayCount": 0,
                            "PlaybackPositionTicks": 0
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: db_dir.clone(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        *state.library_paths.write().await = Some(crate::state::LibraryPaths {
            kodi_db_dir: db_dir.clone(),
            map_db_path: map_path.clone(),
        });

        let mut conn = schema::open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let ep = JellyfinItem {
            id: "sib-primary".into(),
            name: "Episode 1".into(),
            item_type: "Episode".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            media_sources: Some(vec![
                crate::jellyfin::types::MediaSource {
                    id: "sib-primary".into(),
                    path: None,
                    container: None,
                    size: None,
                    bitrate: None,
                    name: Some("2160p".into()),
                    supports_direct_play: true,
                    supports_direct_stream: true,
                    direct_stream_url: None,
                    transcoding_url: None,
                    default_audio_stream_index: None,
                    default_subtitle_stream_index: None,
                    media_streams: Some(vec![crate::jellyfin::types::MediaStream {
                        stream_type: "Video".into(),
                        index: 0,
                        language: None,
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
                        aspect_ratio: None,
                        profile: None,
                        video_range_type: None,
                        dv_profile: None,
                    }]),
                },
                crate::jellyfin::types::MediaSource {
                    id: "sib-alt".into(),
                    path: None,
                    container: None,
                    size: None,
                    bitrate: None,
                    name: Some("1080p".into()),
                    supports_direct_play: true,
                    supports_direct_stream: true,
                    direct_stream_url: None,
                    transcoding_url: None,
                    default_audio_stream_index: None,
                    default_subtitle_stream_index: None,
                    media_streams: Some(vec![crate::jellyfin::types::MediaStream {
                        stream_type: "Video".into(),
                        index: 0,
                        language: None,
                        codec: Some("hevc".into()),
                        is_external: false,
                        is_text_subtitle: false,
                        supports_external_stream: false,
                        delivery_url: None,
                        is_default: true,
                        is_forced: false,
                        width: Some(1920),
                        height: Some(1080),
                        channels: None,
                        aspect_ratio: None,
                        profile: None,
                        video_range_type: None,
                        dv_profile: None,
                    }]),
                },
            ]),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[ep], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-05T10:00:00Z").unwrap();
        drop(conn);

        // 1. Start delta on sib-alt; pause inside server while sib-primary is fetched.
        let delta_client = client.clone();
        let delta_cfg = cfg.clone();
        let delta_state = Arc::clone(&state);
        let mut delta_task = tokio::spawn(async move {
            let items = vec![crate::jellyfin::types::KodiSyncQueueItem {
                item_id: Some("sib-alt".into()),
                item_type: Some("Episode".into()),
                change_type: Some("Updated".into()),
            }];
            apply_kodisync(&delta_client, &delta_cfg, &delta_state, &items).await
        });

        tokio::select! {
            _ = primary_fetched.notified() => {}
            res = &mut delta_task => panic!("delta finished before sib-primary request: {res:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                panic!("timed out waiting for sib-primary request");
            }
        }

        // 2. While delta is paused mid-flight, IPC stop runs for unmapped sib-alt with get_item returning 500.
        fail_get_item.store(true, std::sync::atomic::Ordering::SeqCst);
        let ev = serde_json::json!({
            "event": "ended",
            "item_id": "sib-alt",
            "media_source_id": "sib-alt",
            "play_session_id": "s1",
            "pos": 950.0,
            "duration": 1000.0
        })
        .to_string();
        crate::ipc::handle_event(&ev, &client, &state)
            .await
            .unwrap();
        for _ in 0..40 {
            if !state.has_any_in_flight_userdata().await
                && played_flag.load(std::sync::atomic::Ordering::SeqCst)
            {
                let conn = rusqlite::Connection::open(&videos).unwrap();
                let c: Option<i64> = conn
                    .query_row("SELECT playCount FROM files WHERE idFile=1", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                if c == Some(1) {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        // Verify fallback updated the mapped primary row even though get_item failed.
        let conn = rusqlite::Connection::open(&videos).unwrap();
        let count_after_ipc: Option<i64> = conn
            .query_row("SELECT playCount FROM files WHERE idFile=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count_after_ipc, Some(1));
        drop(conn);

        // 3. Resume delta; it must reject its stale unwatched snapshot so playCount stays 1.
        fail_get_item.store(false, std::sync::atomic::Ordering::SeqCst);
        allow_primary_reply.notify_one();
        assert!(delta_task.await.unwrap().is_err());

        let conn = rusqlite::Connection::open(&videos).unwrap();
        let count_after_stale_delta: Option<i64> = conn
            .query_row("SELECT playCount FROM files WHERE idFile=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count_after_stale_delta, Some(1));

        server_task.abort();
    }

    #[tokio::test]
    async fn failed_fetch_fallback_updates_mapped_row_for_highest_ranked_unmapped_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let db_dir = temp.path().to_path_buf();
        let videos = db_dir.join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let client = JellyfinClient::new(&crate::config::Config::default()).unwrap();

        let mut conn = schema::open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        // Mapped primary item is 1080p, while highest-ranked default source is unmapped 2160p sib-uhd.
        let ep = JellyfinItem {
            id: "ep-1080".into(),
            name: "Episode 1".into(),
            item_type: "Episode".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            media_sources: Some(vec![
                crate::jellyfin::types::MediaSource {
                    id: "ep-1080".into(),
                    path: None,
                    container: None,
                    size: None,
                    bitrate: None,
                    name: Some("1080p".into()),
                    supports_direct_play: true,
                    supports_direct_stream: true,
                    direct_stream_url: None,
                    transcoding_url: None,
                    default_audio_stream_index: None,
                    default_subtitle_stream_index: None,
                    media_streams: Some(vec![crate::jellyfin::types::MediaStream {
                        stream_type: "Video".into(),
                        index: 0,
                        language: None,
                        codec: Some("hevc".into()),
                        is_external: false,
                        is_text_subtitle: false,
                        supports_external_stream: false,
                        delivery_url: None,
                        is_default: true,
                        is_forced: false,
                        width: Some(1920),
                        height: Some(1080),
                        channels: None,
                        aspect_ratio: None,
                        profile: None,
                        video_range_type: None,
                        dv_profile: None,
                    }]),
                },
                crate::jellyfin::types::MediaSource {
                    id: "sib-uhd".into(),
                    path: None,
                    container: None,
                    size: None,
                    bitrate: None,
                    name: Some("2160p".into()),
                    supports_direct_play: true,
                    supports_direct_stream: true,
                    direct_stream_url: None,
                    transcoding_url: None,
                    default_audio_stream_index: None,
                    default_subtitle_stream_index: None,
                    media_streams: Some(vec![crate::jellyfin::types::MediaStream {
                        stream_type: "Video".into(),
                        index: 0,
                        language: None,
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
                        aspect_ratio: None,
                        profile: None,
                        video_range_type: None,
                        dv_profile: None,
                    }]),
                },
            ]),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[ep], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        let siblings = cache.take_siblings();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-05T10:00:00Z").unwrap();
        MapDb::upsert_siblings(&map_path, &siblings).unwrap();
        drop(conn);

        // Simulate IPC stop on highest-ranked unmapped sibling sib-uhd with get_item returning None (500).
        crate::ipc::apply_stop_local_update(crate::ipc::StopLocalUpdate {
            kodi_db_dir: &db_dir,
            map_db_path: &map_path,
            item_id: "sib-uhd",
            pos: 950.0,
            duration: 1000.0,
            stopped_ok: true,
            fetched_item: None,
            admitted_account_key: "",
            admitted_library_server_id: None,
        })
        .await;

        let conn = rusqlite::Connection::open(&videos).unwrap();
        let count: Option<i64> = conn
            .query_row("SELECT playCount FROM files WHERE idFile=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            count,
            Some(1),
            "highest-ranked unmapped default sibling must update mapped primary row"
        );
    }

    #[tokio::test]
    async fn upgrade_map_db_backfills_sibling_map_before_failed_fetch_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp = tempfile::tempdir().unwrap();
        let db_dir = temp.path().to_path_buf();
        let videos = db_dir.join("MyVideos150.db");
        let map_path = temp.path().join("map.db");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.contains("Ids=ep-1080") {
                        serde_json::json!({
                            "Items": [{
                                "Id": "ep-1080",
                                "Name": "Episode 1",
                                "Type": "Episode",
                                "MediaSources": [
                                    {"Id": "ep-1080", "Name": "1080p"},
                                    {"Id": "sib-uhd", "Name": "2160p"}
                                ]
                            }]
                        })
                        .to_string()
                    } else {
                        serde_json::json!({
                            "Items": [{
                                "Id": "ep-1080",
                                "Name": "Episode 1",
                                "Type": "Episode",
                                "MediaSourceCount": 2
                            }],
                            "TotalRecordCount": 1
                        })
                        .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();

        let mut conn = schema::open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let ep = JellyfinItem {
            id: "ep-1080".into(),
            name: "Episode 1".into(),
            item_type: "Episode".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[ep], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-05T10:00:00Z").unwrap();
        drop(conn);

        // Simulate legacy pre-v0.5.3 map DB: no sibling_map table and no sibling_map_v meta key.
        {
            let mconn = rusqlite::Connection::open(&map_path).unwrap();
            mconn
                .execute_batch(
                    "DROP TABLE IF EXISTS sibling_map; DELETE FROM meta WHERE k='sibling_map_v';",
                )
                .unwrap();
        }
        assert!(
            MapDb::lookup_sibling(&map_path, "sib-uhd")
                .unwrap()
                .is_none()
        );

        backfill_sibling_map(&client, &map_path).await.unwrap();
        assert_eq!(
            MapDb::get_meta(&map_path, "sibling_map_v")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            MapDb::lookup_sibling(&map_path, "sib-uhd")
                .unwrap()
                .as_deref(),
            Some("ep-1080")
        );

        // Failed-fetch fallback on unmapped sib-uhd now updates ep-1080 without any item refresh.
        crate::ipc::apply_stop_local_update(crate::ipc::StopLocalUpdate {
            kodi_db_dir: &db_dir,
            map_db_path: &map_path,
            item_id: "sib-uhd",
            pos: 950.0,
            duration: 1000.0,
            stopped_ok: true,
            fetched_item: None,
            admitted_account_key: "",
            admitted_library_server_id: None,
        })
        .await;
        let conn = rusqlite::Connection::open(&videos).unwrap();
        let count: Option<i64> = conn
            .query_row("SELECT playCount FROM files WHERE idFile=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, Some(1));

        server_task.abort();
    }

    #[tokio::test]
    async fn sibling_map_backfill_retries_after_failure_and_rebuild_defers_marker() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp = tempfile::tempdir().unwrap();
        let videos = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("map.db");

        let fail_server = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_srv = std::sync::Arc::clone(&fail_server);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let fail = std::sync::Arc::clone(&fail_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if fail.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = sock
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let body = if first_line.contains("Ids=ep-1080") {
                        serde_json::json!({
                            "Items": [{
                                "Id": "ep-1080",
                                "Name": "Episode 1",
                                "Type": "Episode",
                                "MediaSources": [
                                    {"Id": "ep-1080", "Name": "1080p"},
                                    {"Id": "sib-uhd", "Name": "2160p"}
                                ]
                            }]
                        })
                        .to_string()
                    } else {
                        serde_json::json!({
                            "Items": [{
                                "Id": "ep-1080",
                                "Name": "Episode 1",
                                "Type": "Episode",
                                "MediaSourceCount": 2
                            }],
                            "TotalRecordCount": 1
                        })
                        .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();

        let mut conn = schema::open_fresh_db(&videos).unwrap();
        let mut cache = FkCache::init(&conn).unwrap();
        let ep = JellyfinItem {
            id: "ep-1080".into(),
            name: "Episode 1".into(),
            item_type: "Episode".into(),
            runtime_ticks: Some(1_000 * 10_000_000),
            ..Default::default()
        };
        bulk_insert_items(&mut conn, &mut cache, &client, &[ep], 0).unwrap();
        finalize_staging_db(&mut conn).unwrap();
        // Simulate an existing map that already had sibling_map_v='1' before manual resync,
        // interrupted right after rebuild_from_pass before sibling rows are persisted.
        MapDb::set_meta(&map_path, "sibling_map_v", "1").unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &cache.take_map(), "2026-12-05T10:00:00Z").unwrap();
        assert_eq!(MapDb::get_meta(&map_path, "sibling_map_v").unwrap(), None);
        drop(conn);

        // First attempt (startup) fails -> marker remains unset so next poll/delta retries.
        assert!(
            ensure_sibling_map_backfilled(&client, &map_path)
                .await
                .is_err()
        );
        assert_eq!(MapDb::get_meta(&map_path, "sibling_map_v").unwrap(), None);

        // Subsequent retry succeeds -> sibling_map populated and marker set to "1".
        fail_server.store(false, std::sync::atomic::Ordering::SeqCst);
        ensure_sibling_map_backfilled(&client, &map_path)
            .await
            .unwrap();
        assert_eq!(
            MapDb::get_meta(&map_path, "sibling_map_v")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            MapDb::lookup_sibling(&map_path, "sib-uhd")
                .unwrap()
                .as_deref(),
            Some("ep-1080")
        );

        server_task.abort();
    }

    #[test]
    fn delta_refresh_scope_escalates_to_full_only_for_library_changes() {
        assert_eq!(delta_refresh_scope(false, false), WidgetScope::UserData);
        assert_eq!(delta_refresh_scope(true, false), WidgetScope::Full);
        assert_eq!(delta_refresh_scope(false, true), WidgetScope::Full);
        assert_eq!(delta_refresh_scope(true, true), WidgetScope::Full);
    }

    #[test]
    fn updated_items_are_structural_metadata_changes() {
        assert!(!structural_from_labels(0, 0, false));
        assert!(structural_from_labels(1, 0, false));
        assert!(structural_from_labels(0, 1, false));
        assert!(structural_from_labels(0, 0, true));
    }

    #[test]
    fn catchup_refresh_scope_refreshes_applied_batches_and_skips_noops() {
        assert_eq!(catchup_refresh_scope(DeltaChanges::default(), false), None);
        assert_eq!(
            catchup_refresh_scope(
                DeltaChanges {
                    applied: true,
                    structural: false,
                },
                false,
            ),
            Some(WidgetScope::UserData),
            "nonempty userdata-only catch-up must refresh widgets"
        );
        assert_eq!(
            catchup_refresh_scope(
                DeltaChanges {
                    applied: true,
                    structural: true,
                },
                false,
            ),
            Some(WidgetScope::Full)
        );
        assert_eq!(
            catchup_refresh_scope(DeltaChanges::default(), true),
            Some(WidgetScope::Full),
            "an outstanding LibraryChanged event needs a Full rebuild"
        );
    }

    #[test]
    fn transition_retry_backoff_grows_and_requests_resync() {
        assert!(retry_backoff_delay(1) < retry_backoff_delay(3));
        assert!(retry_backoff_delay(10) <= std::time::Duration::from_secs(60));
        let state = AppState::new();
        let mut failures = 0u32;
        let mut retry_at = None;
        schedule_transition_retry(&state, &mut failures, &mut retry_at);
        assert_eq!(failures, 1);
        assert!(state.has_pending_resync());
        assert!(retry_at.is_some());
    }

    #[test]
    fn identity_transition_required_detects_mismatch_marker_and_missing_identity() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let base_cfg = Config {
            server_url: "https://jf.test".into(),
            server_id: Some("srv-1".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        assert!(!identity_transition_required(&base_cfg, None));
        let rows = vec![schema::MapEntry {
            jellyfin_id: "movie".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        let matching = LibraryIdentity {
            server_id: "srv-1".into(),
            user_id: "u1".into(),
            server_url: "https://jf.test".into(),
        };
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &matching,
        )
        .unwrap();
        assert!(!identity_transition_required(&base_cfg, None));
        assert!(!identity_transition_required(&base_cfg, Some("srv-1")));
        assert!(identity_transition_required(&base_cfg, Some("srv-other")));

        let mut no_server_id = base_cfg.clone();
        no_server_id.server_id = None;
        assert!(identity_transition_required(&no_server_id, None));
        assert!(!identity_transition_required(&no_server_id, Some("srv-1")));

        let other_server = LibraryIdentity {
            server_id: "srv-2".into(),
            ..matching.clone()
        };
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &other_server,
        )
        .unwrap();
        assert!(identity_transition_required(&base_cfg, None));

        let mut pending = base_cfg.clone();
        pending.pending_library_rebuild = true;
        assert!(identity_transition_required(&pending, Some("srv-2")));
    }

    #[tokio::test]
    async fn failed_startup_identity_probe_blocks_delta_until_identity_resolves() {
        let mock = crate::testutil::spawn_mock_failing(Some("/System/Info/Public"));
        let (client, state) = crate::testutil::client_and_state(&mock);
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let identity = LibraryIdentity {
            server_id: "mock-server".into(),
            user_id: "u1".into(),
            server_url: mock.base.clone(),
        };
        let rows = vec![schema::MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path,
            ..Config::default()
        };
        let worker = tokio::spawn(run_sync_workers(client, cfg, state.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
        assert!(state.library_transition_pending());
        assert!(
            !mock.saw("/KodiSyncQueue"),
            "delta must not run while identity is unresolved: {:?}",
            mock.paths()
        );
        assert!(
            !mock.paths().iter().any(|p| p.contains("/Users/u1/Items?")
                && p.contains("EnableTotalRecordCount=true")),
            "full sync must not run while identity is unresolved: {:?}",
            mock.paths()
        );
    }

    #[tokio::test]
    async fn rebuild_marker_is_honored_when_startup_probe_fails() {
        let mock = crate::testutil::spawn_mock_failing(Some("/System/Info/Public"));
        let (client, state) = crate::testutil::client_and_state(&mock);
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let identity = LibraryIdentity {
            server_id: "old-server".into(),
            user_id: "u1".into(),
            server_url: mock.base.clone(),
        };
        let rows = vec![schema::MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        MapDb::set_meta(&map_path, "force_rebuild", "1").unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("new-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path,
            ..Config::default()
        };
        let worker = tokio::spawn(run_sync_workers(client, cfg, state.clone()));
        let mut saw_library_fetch = false;
        for _ in 0..100 {
            if mock.paths().iter().any(|p| {
                p.contains("/Users/u1/Items?") && p.contains("EnableTotalRecordCount=true")
            }) {
                saw_library_fetch = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
        assert!(
            saw_library_fetch,
            "rebuild marker must trigger a library fetch despite the failed probe: {:?}",
            mock.paths()
        );
    }

    #[test]
    fn commit_library_pair_restores_video_db_when_map_publish_fails() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let map_path = temp.path().join("map.db");
        let map_staging = temp.path().join("missing-map-staging.db");

        let mut old_conn = schema::open_fresh_db(&target).unwrap();
        old_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
                [],
            )
            .unwrap();
        schema::finalize_staging_db(&mut old_conn).unwrap();
        drop(old_conn);

        let mut stg_conn = schema::open_fresh_db(&staging).unwrap();
        stg_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
                [],
            )
            .unwrap();
        schema::finalize_staging_db(&mut stg_conn).unwrap();
        drop(stg_conn);

        let old_map_rows = vec![schema::MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_from_pass(&map_path, 1, &old_map_rows, "2026-01-01T00:00:00Z").unwrap();
        let state = AppState::new();

        let err = commit_library_pair(
            "test-publication",
            &staging,
            &target,
            &map_staging,
            &map_path,
            true,
            &state,
        )
        .unwrap_err();
        assert!(err.to_string().contains("map publish"), "{err}");
        let title: String = rusqlite::Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Original");
        assert!(MapDb::lookup(&map_path, "old").unwrap().is_some());
        assert!(swap_backup_path(&target, true).exists());
        assert!(!publication_journal_path(&map_path).exists());
    }

    #[test]
    fn commit_library_pair_marks_recovery_state_on_recovery_pending() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let map_path = temp.path().join("map.db");
        let map_staging = temp.path().join("missing-map-staging.db");
        {
            let mut stg_conn = schema::open_fresh_db(&staging).unwrap();
            stg_conn
                .execute(
                    "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
                    [],
                )
                .unwrap();
            schema::finalize_staging_db(&mut stg_conn).unwrap();
        }
        let state = AppState::new();
        let err = {
            let _guard = FailParentDirSync::arm(temp.path());
            commit_library_pair(
                "test-publication",
                &staging,
                &target,
                &map_staging,
                &map_path,
                true,
                &state,
            )
            .unwrap_err()
        };
        assert!(matches!(err, JellyError::RecoveryPending(_)), "{err}");
        assert!(state.publication_recovery_pending());
        assert!(state.library_transition_pending());
    }

    #[test]
    fn probe_retry_backoff_does_not_queue_full_resync() {
        let state = AppState::new();
        let mut failures = 0u32;
        let mut retry_at = None;
        schedule_retry_backoff(&mut failures, &mut retry_at);
        assert_eq!(failures, 1);
        assert!(retry_at.is_some());
        assert!(
            !state.has_pending_resync(),
            "identity probe backoff must not queue a full resync"
        );
    }

    #[tokio::test]
    async fn artwork_migration_retries_after_failure_without_full_rebuild() {
        let mock = crate::testutil::spawn_mock();
        let old_base = mock.base.clone();
        let new_base = format!("{old_base}/jellyfin");
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let video_db = temp.path().join("MyVideos150.db");
        let mut conn = schema::open_fresh_db(&video_db).unwrap();
        conn.execute(
            "INSERT INTO art (media_id, media_type, type, url) VALUES (1, 'movie', 'poster', ?1)",
            rusqlite::params![format!("{old_base}/Items/a/Images/Primary")],
        )
        .unwrap();
        schema::finalize_staging_db(&mut conn).unwrap();
        drop(conn);

        let old_identity = LibraryIdentity {
            server_id: "mock-server".into(),
            user_id: "u1".into(),
            server_url: old_base.clone(),
        };
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &[],
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &old_identity,
        )
        .unwrap();
        let mut cfg = Config {
            server_url: new_base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("bad-dir"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        std::fs::write(&cfg.kodi_db_dir, b"not-a-directory").unwrap();
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();

        assert_eq!(
            resolve_library_identity_check(&client, &cfg, &state).await,
            IdentityCheck::Unresolved
        );
        assert_eq!(
            MapDb::library_identity(&map_path).unwrap(),
            Some(old_identity.clone())
        );

        std::fs::remove_file(&cfg.kodi_db_dir).unwrap();
        cfg.kodi_db_dir = temp.path().to_path_buf();
        assert_eq!(
            resolve_library_identity_check(&client, &cfg, &state).await,
            IdentityCheck::Ready
        );
        assert_eq!(
            MapDb::library_identity(&map_path).unwrap().unwrap().server_url,
            new_base
        );
        let url: String = rusqlite::Connection::open(&video_db)
            .unwrap()
            .query_row("SELECT url FROM art LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(url, format!("{new_base}/Items/a/Images/Primary"));

        // A third retry must not rewrite the already-nested URL again.
        assert_eq!(
            resolve_library_identity_check(&client, &cfg, &state).await,
            IdentityCheck::Ready
        );
        let url_after: String = rusqlite::Connection::open(&video_db)
            .unwrap()
            .query_row("SELECT url FROM art LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(url_after, url);
    }

    #[tokio::test]
    async fn artwork_migration_defers_when_live_database_is_locked() {
        let mock = crate::testutil::spawn_mock();
        let old_base = mock.base.clone();
        let new_base = format!("{old_base}/jellyfin");
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let video_db = temp.path().join("MyVideos150.db");
        let mut conn = schema::open_fresh_db(&video_db).unwrap();
        conn.execute(
            "INSERT INTO art (media_id, media_type, type, url) VALUES (1, 'movie', 'poster', ?1)",
            rusqlite::params![format!("{old_base}/Items/a/Images/Primary")],
        )
        .unwrap();
        schema::finalize_staging_db(&mut conn).unwrap();
        conn.execute_batch("BEGIN EXCLUSIVE").unwrap();

        let old_identity = LibraryIdentity {
            server_id: "mock-server".into(),
            user_id: "u1".into(),
            server_url: old_base.clone(),
        };
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &[],
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &old_identity,
        )
        .unwrap();
        let cfg = Config {
            server_url: new_base,
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().to_path_buf(),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();

        assert_eq!(
            resolve_library_identity_check(&client, &cfg, &state).await,
            IdentityCheck::Unresolved
        );
        assert_eq!(
            MapDb::library_identity(&map_path).unwrap(),
            Some(old_identity)
        );
        let url: String = conn
            .query_row("SELECT url FROM art LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(url, format!("{old_base}/Items/a/Images/Primary"));
        conn.execute_batch("ROLLBACK").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deferred_publication_removes_prepared_journal_and_staging() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let map_path = temp.path().join("map.db");
        let map_staging = temp.path().join("map-staging.db");

        let mut old_conn = schema::open_fresh_db(&target).unwrap();
        old_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
                [],
            )
            .unwrap();
        schema::finalize_staging_db(&mut old_conn).unwrap();
        drop(old_conn);

        let mut stg = schema::open_fresh_db(&staging).unwrap();
        stg.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
            [],
        )
        .unwrap();
        schema::finalize_staging_db(&mut stg).unwrap();
        drop(stg);

        std::fs::write(&map_staging, b"staged-map").unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &[], "2026-01-01T00:00:00Z").unwrap();

        // Keep an open handle so the fallback is unsafe, and make the target
        // read-only so the in-place backup fails immediately instead of
        // waiting out its busy timeout.
        let handle = std::fs::File::open(&target).unwrap();
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&target, perms).unwrap();

        let err = commit_library_pair(
            "deferred-publication",
            &staging,
            &target,
            &map_staging,
            &map_path,
            false,
            &AppState::new(),
        )
        .unwrap_err();
        assert!(matches!(err, JellyError::Deferred(_)), "{err}");
        assert!(!publication_journal_path(&map_path).exists());
        assert!(!staging.exists());
        assert!(!map_staging.exists());
        let title: String = rusqlite::Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Original");
        drop(handle);
    }

    struct FailParentDirSync;

    impl FailParentDirSync {
        fn arm(dir: &Path) -> Self {
            FAIL_PARENT_DIR_SYNC.with(|slot| {
                *slot.borrow_mut() = Some(dir.to_path_buf());
            });
            Self
        }
    }

    impl Drop for FailParentDirSync {
        fn drop(&mut self) {
            FAIL_PARENT_DIR_SYNC.with(|slot| *slot.borrow_mut() = None);
        }
    }

    #[test]
    fn journal_durability_failure_returns_recovery_pending_and_recovers_on_retry() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let map_path = temp.path().join("map.db");
        let map_staging = temp.path().join("map-staging.db");
        let mut stg = schema::open_fresh_db(&staging).unwrap();
        stg.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
            [],
        )
        .unwrap();
        schema::finalize_staging_db(&mut stg).unwrap();
        drop(stg);
        std::fs::write(&map_staging, b"staged-map").unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &[], "2026-01-01T00:00:00Z").unwrap();

        let journal_path = publication_journal_path(&map_path);
        {
            let _guard = FailParentDirSync::arm(temp.path());
            let err = commit_library_pair(
                "durability-fail",
                &staging,
                &target,
                &map_staging,
                &map_path,
                false,
                &AppState::new(),
            )
            .unwrap_err();
            assert!(matches!(err, JellyError::RecoveryPending(_)), "{err}");
            assert!(journal_path.exists());
            assert!(!target.try_exists().unwrap());
        }

        let cfg = Config {
            map_db_path: map_path,
            ..Config::default()
        };
        recover_unfinished_publication(&cfg).unwrap();
        assert!(!journal_path.exists());
        assert!(!staging.exists());
        assert!(!map_staging.exists());
    }

    #[test]
    fn recovery_retries_parent_sync_after_journal_removal() {
        let temp = tempfile::tempdir().unwrap();
        let map_dir = temp.path().join("map");
        let video_dir = temp.path().join("video");
        std::fs::create_dir_all(&map_dir).unwrap();
        std::fs::create_dir_all(&video_dir).unwrap();
        let map_path = map_dir.join("map.db");
        let journal_path = publication_journal_path(&map_path);
        let journal = PublicationJournal {
            publication_id: "removal-sync-fail".into(),
            phase: PublicationPhase::Prepared,
            target_video: video_dir.join("MyVideos150.db"),
            staging_video: temp.path().join("staging.db"),
            target_map: map_path.clone(),
            staging_map: temp.path().join("map-staging.db"),
            backup: temp.path().join("bak.db"),
            target_existed: false,
            backup_created: false,
        };
        write_publication_journal(&journal_path, &journal).unwrap();

        let cfg = Config {
            map_db_path: map_path,
            ..Config::default()
        };
        {
            let _guard = FailParentDirSync::arm(&map_dir);
            assert!(recover_unfinished_publication(&cfg).is_err());
            assert!(!journal_path.exists(), "unlink must have completed");
        }
        recover_unfinished_publication(&cfg).unwrap();
    }

    #[test]
    fn swap_refusal_cleans_prepared_journal_without_recovery_pending() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let map_path = temp.path().join("map.db");
        let map_staging = temp.path().join("map-staging.db");
        {
            let conn = rusqlite::Connection::open(&target).unwrap();
            conn.execute_batch("CREATE TABLE version (foo INTEGER);")
                .unwrap();
        }
        let mut stg = schema::open_fresh_db(&staging).unwrap();
        stg.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
            [],
        )
        .unwrap();
        schema::finalize_staging_db(&mut stg).unwrap();
        drop(stg);
        std::fs::write(&map_staging, b"staged-map").unwrap();
        MapDb::rebuild_from_pass(&map_path, 1, &[], "2026-01-01T00:00:00Z").unwrap();

        let err = commit_library_pair(
            "refused-publication",
            &staging,
            &target,
            &map_staging,
            &map_path,
            false,
            &AppState::new(),
        )
        .unwrap_err();
        assert!(!matches!(err, JellyError::RecoveryPending(_)), "{err}");
        assert!(!publication_journal_path(&map_path).exists());
        assert!(!staging.exists());
        assert!(!map_staging.exists());
    }

    #[test]
    fn deferred_publication_returns_recovery_pending_when_journal_removal_fails() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let journal_path = publication_journal_path(&map_path);
        // A directory at the journal path makes remove_file fail.
        std::fs::create_dir_all(&journal_path).unwrap();
        let journal = PublicationJournal {
            publication_id: "deferred".into(),
            phase: PublicationPhase::Prepared,
            target_video: temp.path().join("MyVideos150.db"),
            staging_video: temp.path().join("staging.db"),
            target_map: map_path,
            staging_map: temp.path().join("map-staging.db"),
            backup: temp.path().join("bak.db"),
            target_existed: false,
            backup_created: false,
        };
        std::fs::write(&journal.staging_video, b"staging").unwrap();
        std::fs::write(&journal.staging_map, b"staging-map").unwrap();

        let err = abort_deferred_publication(&journal, &journal_path).unwrap_err();
        assert!(matches!(err, JellyError::RecoveryPending(_)), "{err}");
        assert!(!journal.staging_video.exists());
        assert!(!journal.staging_map.exists());
    }

    #[cfg(unix)]
    #[test]
    fn recovery_journal_removal_failure_keeps_recovery_pending_until_retry() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let map_dir = temp.path().join("map");
        let video_dir = temp.path().join("video");
        std::fs::create_dir_all(&map_dir).unwrap();
        std::fs::create_dir_all(&video_dir).unwrap();
        let map_path = map_dir.join("map.db");
        let journal_path = publication_journal_path(&map_path);
        // Pre-create the publication lock so a read-only map dir still allows
        // lock acquisition while blocking journal removal.
        std::fs::write(publication_lock_path(&map_path), b"").unwrap();
        let journal = PublicationJournal {
            publication_id: "recovery-remove-fail".into(),
            phase: PublicationPhase::Prepared,
            target_video: video_dir.join("MyVideos150.db"),
            staging_video: temp.path().join("staging.db"),
            target_map: map_path.clone(),
            staging_map: temp.path().join("map-staging.db"),
            backup: temp.path().join("bak.db"),
            target_existed: false,
            backup_created: false,
        };
        write_publication_journal(&journal_path, &journal).unwrap();

        let mut perms = std::fs::metadata(&map_dir).unwrap().permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(&map_dir, perms).unwrap();

        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        assert!(recover_unfinished_publication(&cfg).is_err());
        assert!(journal_path.exists(), "journal must remain for retry");

        let mut perms = std::fs::metadata(&map_dir).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&map_dir, perms).unwrap();
        recover_unfinished_publication(&cfg).unwrap();
        assert!(!journal_path.exists());
    }

    #[test]
    fn failed_rollback_reports_recovery_pending_and_keeps_journal() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let backup = temp.path().join("backup.db");
        let map_path = temp.path().join("map.db");
        let journal_path = publication_journal_path(&map_path);
        // A directory at the target path makes restore fail immediately.
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(&backup, b"backup-bytes").unwrap();
        let mut journal = PublicationJournal {
            publication_id: "rb-fail".into(),
            phase: PublicationPhase::VideoInstalled,
            target_video: target,
            staging_video: temp.path().join("staging.db"),
            target_map: map_path.clone(),
            staging_map: temp.path().join("map-staging.db"),
            backup,
            target_existed: true,
            backup_created: true,
        };

        let state = Arc::new(AppState::new());
        let err = await_failed_rollback(
            &journal_path,
            &mut journal,
            "journal update failed",
            JellyError::Other("orig".into()),
            &state,
        )
        .unwrap_err();
        assert!(matches!(err, JellyError::RecoveryPending(_)), "{err}");
        assert!(journal_path.exists());
        assert_eq!(journal.phase, PublicationPhase::Rollback);
    }

    #[test]
    fn map_publish_failure_removes_new_video_when_target_was_absent_and_ignores_stale_backup() {
        for identity_switch in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let target = temp.path().join("MyVideos150.db");
            let staging = temp.path().join("staging.db");
            let map_path = temp.path().join("map.db");
            let map_staging = temp.path().join("missing-map-staging.db");
            let stale_backup = swap_backup_path(&target, identity_switch);
            std::fs::write(&stale_backup, b"stale-recovery-point").unwrap();

            let mut stg = schema::open_fresh_db(&staging).unwrap();
            stg.execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
                [],
            )
            .unwrap();
            schema::finalize_staging_db(&mut stg).unwrap();
            drop(stg);
            let old_rows = vec![schema::MapEntry {
                jellyfin_id: "old".into(),
                kind: "movie".into(),
                kodi_id: 1,
                file_id: 1,
            }];
            MapDb::rebuild_from_pass(&map_path, 1, &old_rows, "2026-01-01T00:00:00Z").unwrap();

            let err = commit_library_pair(
                "absent-target-publication",
                &staging,
                &target,
                &map_staging,
                &map_path,
                identity_switch,
                &AppState::new(),
            )
            .unwrap_err();
            assert!(err.to_string().contains("map publish"), "{err}");
            assert!(
                !target.try_exists().unwrap(),
                "freshly installed video DB must be removed on rollback"
            );
            assert_eq!(std::fs::read(&stale_backup).unwrap(), b"stale-recovery-point");
            assert!(MapDb::lookup(&map_path, "old").unwrap().is_some());
            assert!(!publication_journal_path(&map_path).exists());
        }
    }

    #[test]
    fn publication_journal_completes_or_undoes_publication_after_video_write() {
        for identity_switch in [false, true] {
            for undo in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let target = temp.path().join("MyVideos150.db");
                let staging = temp.path().join("staging.db");
                let map_path = temp.path().join("map.db");
                let map_staging = temp.path().join("map-staging.db");
                let backup = swap_backup_path(&target, identity_switch);

                let mut old_conn = schema::open_fresh_db(&target).unwrap();
                old_conn
                    .execute(
                        "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
                        [],
                    )
                    .unwrap();
                schema::finalize_staging_db(&mut old_conn).unwrap();
                drop(old_conn);

                let old_identity = LibraryIdentity {
                    server_id: if identity_switch { "old-srv" } else { "same-srv" }.into(),
                    user_id: "u1".into(),
                    server_url: "https://old.test".into(),
                };
                let old_rows = vec![schema::MapEntry {
                    jellyfin_id: "old".into(),
                    kind: "movie".into(),
                    kodi_id: 1,
                    file_id: 1,
                }];
                MapDb::rebuild_and_finalize_with_identity(
                    &map_path,
                    1,
                    &old_rows,
                    &[],
                    false,
                    "2026-01-01T00:00:00Z",
                    &old_identity,
                )
                .unwrap();

                let mut stg = schema::open_fresh_db(&staging).unwrap();
                stg.execute(
                    "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
                    [],
                )
                .unwrap();
                schema::finalize_staging_db(&mut stg).unwrap();
                drop(stg);

                let new_identity = LibraryIdentity {
                    server_id: if identity_switch { "new-srv" } else { "same-srv" }.into(),
                    user_id: "u1".into(),
                    server_url: "https://new.test".into(),
                };
                let new_rows = vec![schema::MapEntry {
                    jellyfin_id: "new".into(),
                    kind: "movie".into(),
                    kodi_id: 2,
                    file_id: 2,
                }];
                stage_map_rebuild(
                    &map_path,
                    &map_staging,
                    &MapRebuildPlan {
                        publication_id: "crashed-publication",
                        count: 1,
                        rows: &new_rows,
                        siblings: &[],
                        sibling_map_complete: false,
                        delta_boundary: "2026-02-01T00:00:00Z",
                        identity: Some(&new_identity),
                    },
                )
                .unwrap();

                let backup_created = schema::prepare_swap_backup(&target, &backup).unwrap();
                let journal_path = publication_journal_path(&map_path);
                let mut journal = PublicationJournal {
                    publication_id: "crashed-publication".into(),
                    phase: PublicationPhase::Prepared,
                    target_video: target.clone(),
                    staging_video: staging.clone(),
                    target_map: map_path.clone(),
                    staging_map: map_staging.clone(),
                    backup: backup.clone(),
                    target_existed: true,
                    backup_created,
                };
                write_publication_journal(&journal_path, &journal).unwrap();
                let outcome = schema::swap_into_place_with_snapshot(
                    &staging,
                    &target,
                    &backup,
                    backup_created,
                )
                .unwrap();
                assert!(outcome.live_updated);
                journal.phase = PublicationPhase::VideoInstalled;
                write_publication_journal(&journal_path, &journal).unwrap();
                if undo {
                    std::fs::remove_file(&map_staging).unwrap();
                }

                let cfg = Config {
                    map_db_path: map_path.clone(),
                    ..Config::default()
                };
                recover_unfinished_publication(&cfg).unwrap();
                assert!(!journal_path.exists());
                let title: String = rusqlite::Connection::open(&target)
                    .unwrap()
                    .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
                    .unwrap();
                if undo {
                    assert_eq!(title, "Original");
                    assert!(MapDb::lookup(&map_path, "old").unwrap().is_some());
                    assert_eq!(
                        MapDb::library_identity(&map_path).unwrap(),
                        Some(old_identity)
                    );
                } else {
                    assert_eq!(title, "Replacement");
                    assert!(MapDb::lookup(&map_path, "new").unwrap().is_some());
                    assert_eq!(
                        MapDb::library_identity(&map_path).unwrap(),
                        Some(new_identity)
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn empty_map_rebuild_preserves_existing_backup() {
        let mock = crate::testutil::spawn_mock();
        let temp = tempfile::tempdir().unwrap();
        let db_dir = temp.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let target = db_dir.join("MyVideos150.db");
        let mut conn = schema::open_fresh_db(&target).unwrap();
        schema::finalize_staging_db(&mut conn).unwrap();
        drop(conn);
        let normal_backup = swap_backup_path(&target, false);
        let identity_backup = swap_backup_path(&target, true);
        std::fs::write(&normal_backup, b"existing-recovery-point").unwrap();

        let map_path = temp.path().join("map.db");
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: db_dir,
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            pending_library_rebuild: true,
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        let worker = tokio::spawn(run_sync_workers(client, cfg, state.clone()));
        let deadline = Instant::now() + std::time::Duration::from_secs(6);
        while Instant::now() < deadline
            && (state.library_transition_pending() || !map_path.exists())
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!state.library_transition_pending());
        assert!(map_path.exists());
        assert_eq!(
            std::fs::read(&normal_backup).unwrap(),
            b"existing-recovery-point"
        );
        assert!(identity_backup.is_file());
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
    }

    #[tokio::test]
    async fn marked_empty_map_transition_clears_after_deferred_sync_succeeds() {
        let mock = crate::testutil::spawn_mock();
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            pending_library_rebuild: true,
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        state.set_playing(true);
        let worker = tokio::spawn(run_sync_workers(client.clone(), cfg, state.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(state.library_transition_pending());
        state.set_playing(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(6);
        while Instant::now() < deadline
            && (state.library_transition_pending() || !map_path.exists())
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!state.library_transition_pending());
        assert!(map_path.exists());
        let reply = crate::ipc::dispatch("SEARCH movie", &client, &state)
            .await
            .expect("guarded IPC must work after the deferred sync publishes");
        assert!(reply.is_array());
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
    }

    #[tokio::test]
    async fn marked_empty_map_retries_after_offline_failure_and_clears_fence() {
        let mock = crate::testutil::spawn_mock_toggle("IncludeItemTypes=Movie%2CSeries%2CBoxSet");
        mock.set_failing(true);
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            pending_library_rebuild: true,
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        let worker = tokio::spawn(run_sync_workers(client.clone(), cfg, state.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(state.library_transition_pending());
        mock.set_failing(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(6);
        while Instant::now() < deadline
            && (state.library_transition_pending() || !map_path.exists())
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!state.library_transition_pending());
        assert!(map_path.exists());
        let reply = crate::ipc::dispatch("SEARCH movie", &client, &state)
            .await
            .expect("guarded IPC must work after the retried sync publishes");
        assert!(reply.is_array());
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
    }

    #[tokio::test]
    async fn probe_retries_resume_delta_without_queueing_full_resync() {
        let mock = crate::testutil::spawn_mock_toggle("/System/Info/Public");
        mock.set_failing(true);
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let identity = LibraryIdentity {
            server_id: "mock-server".into(),
            user_id: "u1".into(),
            server_url: mock.base.clone(),
        };
        let rows = vec![schema::MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        let worker = tokio::spawn(run_sync_workers(client.clone(), cfg, state.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(state.library_transition_pending());
        assert!(
            !state.has_pending_resync(),
            "probe failure backoff must not queue a full resync"
        );
        mock.set_failing(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(6);
        while Instant::now() < deadline && state.library_transition_pending() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!state.library_transition_pending());
        for _ in 0..50 {
            if mock.saw("/Jellyfin.Plugin.KodiSyncQueue") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(mock.saw("/Jellyfin.Plugin.KodiSyncQueue"));
        assert!(
            !mock
                .paths()
                .iter()
                .any(|p| p.contains("IncludeItemTypes=Movie%2CSeries%2CBoxSet")),
            "identity verification must resume delta, not a full sync: {:?}",
            mock.paths()
        );
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
    }

    #[tokio::test]
    async fn full_sync_refuses_when_unresolved_journal_and_preserves_backup() {
        let mock = crate::testutil::spawn_mock();
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let map_path = temp.path().join("map.db");
        let backup = swap_backup_path(&target, false);
        std::fs::write(&backup, b"original-backup-bytes").unwrap();
        // A directory at the target path makes rollback fail immediately.
        std::fs::create_dir_all(&target).unwrap();
        let journal_path = publication_journal_path(&map_path);
        let journal = PublicationJournal {
            publication_id: "recovery-pending".into(),
            phase: PublicationPhase::Prepared,
            target_video: target.clone(),
            staging_video: temp.path().join("staging.db"),
            target_map: map_path.clone(),
            staging_map: temp.path().join("map-staging.db"),
            backup: backup.clone(),
            target_existed: true,
            backup_created: true,
        };
        write_publication_journal(&journal_path, &journal).unwrap();

        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().to_path_buf(),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        assert!(recover_unfinished_publication(&cfg).is_err());
        assert!(journal_path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"original-backup-bytes");

        let err = full_sync(&client, &cfg, &state).await.unwrap_err();
        assert!(matches!(err, JellyError::RecoveryPending(_)), "{err}");
        assert!(mock.paths().is_empty());
        assert!(journal_path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"original-backup-bytes");
    }

    #[test]
    fn rollback_phase_recovery_never_publishes_staged_map() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let map_path = temp.path().join("map.db");
        let map_staging = temp.path().join("map-staging.db");
        let backup = swap_backup_path(&target, false);

        let mut old_conn = schema::open_fresh_db(&target).unwrap();
        old_conn
            .execute(
                "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Original')",
                [],
            )
            .unwrap();
        schema::finalize_staging_db(&mut old_conn).unwrap();
        drop(old_conn);

        let old_identity = LibraryIdentity {
            server_id: "old-srv".into(),
            user_id: "u1".into(),
            server_url: "https://old.test".into(),
        };
        let old_rows = vec![schema::MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &old_rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &old_identity,
        )
        .unwrap();

        let mut stg = schema::open_fresh_db(&staging).unwrap();
        stg.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
            [],
        )
        .unwrap();
        schema::finalize_staging_db(&mut stg).unwrap();
        drop(stg);
        let new_identity = LibraryIdentity {
            server_id: "new-srv".into(),
            user_id: "u1".into(),
            server_url: "https://new.test".into(),
        };
        let new_rows = vec![schema::MapEntry {
            jellyfin_id: "new".into(),
            kind: "movie".into(),
            kodi_id: 2,
            file_id: 2,
        }];
        stage_map_rebuild(
            &map_path,
            &map_staging,
            &MapRebuildPlan {
                publication_id: "rollback-pub",
                count: 1,
                rows: &new_rows,
                siblings: &[],
                sibling_map_complete: false,
                delta_boundary: "2026-02-01T00:00:00Z",
                identity: Some(&new_identity),
            },
        )
        .unwrap();
        let backup_created = schema::prepare_swap_backup(&target, &backup).unwrap();
        let outcome =
            schema::swap_into_place_with_snapshot(&staging, &target, &backup, backup_created)
                .unwrap();
        assert!(outcome.live_updated);

        // Simulate a crash after the video rollback finished but while the staged
        // map was still present, with a durable rollback-only journal phase.
        schema::restore_from_backup(&backup, &target).unwrap();
        let journal_path = publication_journal_path(&map_path);
        write_publication_journal(
            &journal_path,
            &PublicationJournal {
                publication_id: "rollback-pub".into(),
                phase: PublicationPhase::Rollback,
                target_video: target.clone(),
                staging_video: staging.clone(),
                target_map: map_path.clone(),
                staging_map: map_staging.clone(),
                backup: backup.clone(),
                target_existed: true,
                backup_created,
            },
        )
        .unwrap();
        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        recover_unfinished_publication(&cfg).unwrap();
        assert!(!journal_path.exists());
        assert!(!map_staging.exists());
        let title: String = rusqlite::Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Original");
        assert!(MapDb::lookup(&map_path, "old").unwrap().is_some());
        assert!(MapDb::lookup(&map_path, "new").unwrap().is_none());
        assert_eq!(
            MapDb::library_identity(&map_path).unwrap(),
            Some(old_identity)
        );
    }

    #[test]
    fn recovery_read_error_leaves_video_map_and_journal_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let staging = temp.path().join("staging.db");
        let mut stg = schema::open_fresh_db(&staging).unwrap();
        stg.execute(
            "INSERT INTO movie (idMovie, idFile, c00) VALUES (1, 1, 'Replacement')",
            [],
        )
        .unwrap();
        schema::finalize_staging_db(&mut stg).unwrap();
        drop(stg);
        std::fs::rename(&staging, &target).unwrap();

        let map_path = temp.path().join("map-dir");
        std::fs::create_dir_all(&map_path).unwrap();
        let map_staging = temp.path().join("map-staging.db");
        std::fs::write(&map_staging, b"staged-map").unwrap();
        let journal_path = publication_journal_path(&map_path);
        write_publication_journal(
            &journal_path,
            &PublicationJournal {
                publication_id: "read-error-pub".into(),
                phase: PublicationPhase::VideoInstalled,
                target_video: target.clone(),
                staging_video: temp.path().join("staging.db"),
                target_map: map_path.clone(),
                staging_map: map_staging.clone(),
                backup: swap_backup_path(&target, false),
                target_existed: false,
                backup_created: false,
            },
        )
        .unwrap();
        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        assert!(recover_unfinished_publication(&cfg).is_err());
        assert!(journal_path.exists());
        assert!(map_staging.exists());
        let title: String = rusqlite::Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Replacement");
    }

    #[test]
    fn recovery_rereads_journal_after_waiting_for_publication_lock() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("MyVideos150.db");
        let backup = swap_backup_path(&target, false);
        for (path, title) in [(&target, "New"), (&backup, "Old")] {
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute("CREATE TABLE movie (c00 TEXT)", []).unwrap();
            conn.execute("INSERT INTO movie VALUES (?1)", [title]).unwrap();
        }
        let map_path = temp.path().join("map.db");
        let journal_path = publication_journal_path(&map_path);
        write_publication_journal(
            &journal_path,
            &PublicationJournal {
                publication_id: "stale-prepared".into(),
                phase: PublicationPhase::Prepared,
                target_video: target.clone(),
                staging_video: temp.path().join("staging.db"),
                target_map: map_path.clone(),
                staging_map: temp.path().join("map-staging.db"),
                backup: backup.clone(),
                target_existed: true,
                backup_created: true,
            },
        )
        .unwrap();
        let lock_path = publication_lock_path(&map_path);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let journal_for_thread = journal_path.clone();
        let handle = std::thread::spawn(move || {
            let _lock = acquire_swap_lock(&lock_path).unwrap();
            locked_tx.send(()).unwrap();
            go_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            std::fs::remove_file(&journal_for_thread).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
        });
        locked_rx.recv().unwrap();
        go_tx.send(()).unwrap();
        let started = Instant::now();
        let cfg = Config {
            map_db_path: map_path,
            ..Config::default()
        };
        recover_unfinished_publication(&cfg).unwrap();
        let elapsed = started.elapsed();
        handle.join().unwrap();
        assert!(elapsed >= std::time::Duration::from_millis(50));
        let title: String = rusqlite::Connection::open(&target)
            .unwrap()
            .query_row("SELECT c00 FROM movie LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "New", "stale journal must not roll back after publisher completes");
    }

    #[tokio::test]
    async fn identity_probe_retries_while_playback_is_active() {
        let mock = crate::testutil::spawn_mock_toggle("/System/Info/Public");
        mock.set_failing(true);
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let identity = LibraryIdentity {
            server_id: "mock-server".into(),
            user_id: "u1".into(),
            server_url: mock.base.clone(),
        };
        let rows = vec![schema::MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path,
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        state.set_playing(true);
        let worker = tokio::spawn(run_sync_workers(client, cfg, state.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(state.library_transition_pending());
        mock.set_failing(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(6);
        while Instant::now() < deadline && state.library_transition_pending() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            !state.library_transition_pending(),
            "read-only identity probing must progress while playback is active"
        );
        assert!(state.is_playing());
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
    }

    #[tokio::test]
    async fn recovery_pending_keeps_transition_fence_despite_matching_identity() {
        let mock = crate::testutil::spawn_mock();
        let (client, state) = crate::testutil::client_and_state(&mock);
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let identity = LibraryIdentity {
            server_id: "mock-server".into(),
            user_id: "u1".into(),
            server_url: mock.base.clone(),
        };
        let rows = vec![schema::MapEntry {
            jellyfin_id: "old".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        let journal_path = publication_journal_path(&map_path);
        write_publication_journal(
            &journal_path,
            &PublicationJournal {
                publication_id: "pending".into(),
                phase: PublicationPhase::Prepared,
                target_video: temp.path().join("MyVideos150.db"),
                staging_video: temp.path().join("staging.db"),
                // A mismatched target forces recovery to keep failing.
                target_map: temp.path().join("other-map.db"),
                staging_map: temp.path().join("map-staging.db"),
                backup: temp.path().join("bak.db"),
                target_existed: false,
                backup_created: false,
            },
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path,
            ..Config::default()
        };
        let worker = tokio::spawn(run_sync_workers(client, cfg, state.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(state.library_transition_pending());
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
        assert!(
            state.library_transition_pending(),
            "matching identity must not clear the fence while recovery is pending"
        );
    }

    #[tokio::test]
    async fn verified_identity_stays_unfenced_after_queued_resync_terminal_failure() {
        let mock = crate::testutil::spawn_mock_toggle("/System/Info/Public");
        mock.set_failing(true);
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let identity = LibraryIdentity {
            server_id: "mock-server".into(),
            user_id: "u1".into(),
            server_url: mock.base.clone(),
        };
        let rows: Vec<schema::MapEntry> = (0..10)
            .map(|i| schema::MapEntry {
                jellyfin_id: format!("old-{i}"),
                kind: "movie".into(),
                kodi_id: i64::from(i) + 1,
                file_id: i64::from(i) + 1,
            })
            .collect();
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            10,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("mock-server".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path,
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        let worker = tokio::spawn(run_sync_workers(client.clone(), cfg, state.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(state.library_transition_pending());
        state.request_resync();
        mock.set_failing(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(6);
        while Instant::now() < deadline && state.library_transition_pending() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            !state.library_transition_pending(),
            "verified identity must lift the transition fence even with a manual resync queued"
        );
        let deadline = Instant::now() + std::time::Duration::from_secs(8);
        while Instant::now() < deadline && state.has_pending_resync() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!state.has_pending_resync());
        assert!(!state.library_transition_pending());
        let reply = crate::ipc::dispatch("SEARCH movie", &client, &state)
            .await
            .expect("account-bound IPC must remain usable after terminal resync failure");
        assert!(reply.is_array());
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
    }

    #[test]
    fn classify_library_format_version_cases() {
        assert_eq!(
            classify_library_format_version(Ok(None), 1),
            LibraryFormatAction::UpgradeNeeded {
                stored: 0,
                target: 1
            }
        );
        assert_eq!(
            classify_library_format_version(Ok(Some("0".into())), 1),
            LibraryFormatAction::UpgradeNeeded {
                stored: 0,
                target: 1
            }
        );
        assert_eq!(
            classify_library_format_version(Ok(Some("1".into())), 1),
            LibraryFormatAction::UpToDate
        );
        assert_eq!(
            classify_library_format_version(Ok(Some("2".into())), 1),
            LibraryFormatAction::DowngradeDetected {
                stored: 2,
                current: 1
            }
        );
        for bad in ["", "abc", "-1", "999999999999999999"] {
            assert_eq!(
                classify_library_format_version(Ok(Some(bad.into())), 1),
                LibraryFormatAction::InvalidOrUnreadable,
                "expected InvalidOrUnreadable for {bad:?}"
            );
        }
        assert_eq!(
            classify_library_format_version(Err(JellyError::Offline), 1),
            LibraryFormatAction::InvalidOrUnreadable
        );
    }

    #[test]
    fn evaluate_library_format_upgrade_reads_map_db() {
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            map_db_path: map_path.clone(),
            ..Config::default()
        };

        // Missing key on populated DB -> UpgradeNeeded
        MapDb::set_meta(&map_path, "last_full_sync", "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(
            evaluate_library_format_upgrade(&cfg),
            LibraryFormatAction::UpgradeNeeded {
                stored: 0,
                target: schema::LIBRARY_FORMAT_VERSION
            }
        );

        // Matching version -> UpToDate
        MapDb::set_meta(
            &map_path,
            schema::LIBRARY_FORMAT_VERSION_META_KEY,
            &schema::LIBRARY_FORMAT_VERSION.to_string(),
        )
        .unwrap();
        assert_eq!(
            evaluate_library_format_upgrade(&cfg),
            LibraryFormatAction::UpToDate
        );

        // Unreadable directory path -> InvalidOrUnreadable
        let dir_cfg = Config {
            map_db_path: temp.path().to_path_buf(),
            ..Config::default()
        };
        assert_eq!(
            evaluate_library_format_upgrade(&dir_cfg),
            LibraryFormatAction::InvalidOrUnreadable
        );
    }

    #[test]
    fn format_upgrade_state_transient_errors_do_not_burn_cap() {
        let mut st = FormatUpgradeState::default();
        st.mark_checked_result(LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: 1,
        });
        assert!(st.checked);
        assert!(st.pending);
        assert_eq!(st.hard_failures, 0);

        assert_eq!(
            st.record_error(&JellyError::Offline),
            FormatUpgradeErrorOutcome::Transient
        );
        assert_eq!(
            st.record_error(&JellyError::Deferred("busy".into())),
            FormatUpgradeErrorOutcome::Deferred
        );
        let busy = JellyError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        assert_eq!(st.record_error(&busy), FormatUpgradeErrorOutcome::Transient);
        let locked = JellyError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
            None,
        ));
        assert_eq!(
            st.record_error(&locked),
            FormatUpgradeErrorOutcome::Transient
        );

        assert!(st.pending);
        assert_eq!(st.hard_failures, 0);
    }

    #[test]
    fn format_upgrade_state_hard_failures_cap_at_three_even_with_interleaved_transient() {
        let mut st = FormatUpgradeState::default();
        st.mark_checked_result(LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: 1,
        });

        let hard = JellyError::Other("boom".into());
        assert_eq!(
            st.record_error(&hard),
            FormatUpgradeErrorOutcome::HardRetry {
                attempts: 1,
                delay: retry_backoff_delay(1),
            }
        );
        assert!(st.pending);
        assert_eq!(st.hard_failures, 1);

        // Interleaved transient error must not reset hard_failures.
        assert_eq!(
            st.record_error(&JellyError::Offline),
            FormatUpgradeErrorOutcome::Transient
        );
        assert!(st.pending);
        assert_eq!(st.hard_failures, 1);

        assert_eq!(
            st.record_error(&hard),
            FormatUpgradeErrorOutcome::HardRetry {
                attempts: 2,
                delay: retry_backoff_delay(2),
            }
        );
        assert!(st.pending);
        assert_eq!(st.hard_failures, 2);

        assert_eq!(
            st.record_error(&hard),
            FormatUpgradeErrorOutcome::Capped { attempts: 3 }
        );
        assert!(!st.pending);
        assert_eq!(st.hard_failures, LIBRARY_FORMAT_UPGRADE_MAX_FAILURES);
    }

    #[test]
    fn format_upgrade_state_manual_resync_clears_silently() {
        let mut st = FormatUpgradeState::default();
        st.mark_checked_result(LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: 1,
        });
        let _ = st.record_error(&JellyError::Other("err".into()));
        assert!(st.pending);
        assert_eq!(st.hard_failures, 1);

        st.clear_silent();
        assert!(!st.pending);
        assert_eq!(st.hard_failures, 0);
        assert!(st.checked);
    }

    #[test]
    fn format_upgrade_state_cancelled_and_recovery_pending_preserve_pending() {
        let mut st = FormatUpgradeState::default();
        st.mark_checked_result(LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: 1,
        });

        assert_eq!(
            st.record_error(&JellyError::Cancelled),
            FormatUpgradeErrorOutcome::Cancelled
        );
        assert!(st.pending);
        assert_eq!(st.hard_failures, 0);

        assert_eq!(
            st.record_error(&JellyError::RecoveryPending("pending".into())),
            FormatUpgradeErrorOutcome::RecoveryPending
        );
        assert!(st.pending);
        assert_eq!(st.hard_failures, 0);
    }

    #[test]
    fn deferred_format_upgrade_recovery_failure_preserves_ownership_without_resync() {
        let app_state = AppState::new();
        let mut st = FormatUpgradeState::default();
        st.mark_checked_result(LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: 1,
        });

        assert_eq!(
            st.record_error(&JellyError::Deferred("busy".into())),
            FormatUpgradeErrorOutcome::Deferred
        );
        assert!(st.pending);
        assert_eq!(st.hard_failures, 0);

        let mut recovery_pending = false;
        let mut block_delta = false;
        let mut failures = 0u32;
        let mut retry_at = None;
        schedule_format_upgrade_recovery_retry(
            &app_state,
            &mut recovery_pending,
            &mut block_delta,
            &mut failures,
            &mut retry_at,
        );

        assert!(recovery_pending);
        assert!(block_delta);
        assert!(app_state.library_transition_pending());
        assert!(!app_state.has_pending_resync());
        assert_eq!(failures, 1);
        assert!(retry_at.is_some());
        assert!(st.pending);
    }

    #[test]
    fn format_upgrade_startup_does_not_fence_delta_or_playback() {
        let block_delta = false;
        let confirmed_rebuild = false;
        let mut st = FormatUpgradeState::default();

        assert!(should_check_library_format_upgrade(
            st.checked, false, false, false, false, false
        ));
        assert!(!should_check_library_format_upgrade(
            true, false, false, false, false, false
        ));
        assert!(!should_check_library_format_upgrade(
            false, true, false, false, false, false
        ));
        assert!(!should_check_library_format_upgrade(
            false, false, true, false, false, false
        ));
        assert!(!should_check_library_format_upgrade(
            false, false, false, true, false, false
        ));
        assert!(!should_check_library_format_upgrade(
            false, false, false, false, true, false
        ));
        assert!(!should_check_library_format_upgrade(
            false, false, false, false, false, true
        ));

        st.mark_checked_result(LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: 1,
        });
        assert!(st.pending);
        assert!(!block_delta);
        assert!(!confirmed_rebuild);
    }

    #[test]
    fn format_upgrade_commit_rebases_recent_and_unsent_local_playback() {
        let dir = tempfile::tempdir().unwrap();
        let live_video = dir.path().join("MyVideos149.db");
        let staging_video = dir.path().join("MyVideos149.staging.db");
        let live_map = dir.path().join("map.db");
        let staging_map = dir.path().join("map.staging.db");

        let init_video = |path: &Path, play_count: Option<i64>, last_played: Option<&str>| {
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (1, 'movie.mkv', ?1, ?2)",
                rusqlite::params![play_count, last_played],
            )
            .unwrap();
            conn.execute("INSERT INTO movie (idMovie, idFile) VALUES (10, 1)", [])
                .unwrap();
        };
        let init_map = |path: &Path, file_id: i64| {
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('m1', 'movie', 10, ?1)",
                rusqlite::params![file_id],
            )
            .unwrap();
        };

        let app_state = AppState::new();

        // Case 1: Stop write lands after userdata_epoch_before (even before swap lock).
        init_video(&live_video, Some(1), Some("2027-01-01 12:00:00"));
        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            conn.execute(
                "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) \
                 VALUES (1, 123.5, 600.0, 'VideoPlayer', 1)",
                [],
            )
            .unwrap();
        }
        init_map(&live_map, 1);
        init_video(&staging_video, Some(0), None);
        init_map(&staging_map, 1);

        let epoch_before = app_state.userdata_epoch();
        app_state.record_local_userdata_write("m1", true);

        let _ = commit_library_pair_with_rebase(
            "pub-1",
            &staging_video,
            &live_video,
            &staging_map,
            &live_map,
            false,
            &app_state,
            Some(epoch_before),
        )
        .unwrap();

        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            let (pc, lp): (Option<i64>, Option<String>) = conn
                .query_row(
                    "SELECT playCount, lastPlayed FROM files WHERE idFile = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(pc, Some(1));
            assert_eq!(lp.as_deref(), Some("2027-01-01 12:00:00"));
            let bm: (f64, f64) = conn
                .query_row(
                    "SELECT timeInSeconds, totalTimeInSeconds FROM bookmark WHERE idFile = 1 AND type = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(bm, (123.5, 600.0));
        }

        // Case 2: Failed stop report (stopped_ok = false) must be protected from
        // a stale KodiSync delta during retry backoff AND survive a retry that
        // captures a newer userdata_epoch_before while staged DB stays stale.
        app_state.record_local_userdata_write("m1", false);
        let delta_epoch = app_state.userdata_epoch();
        let stale_item = JellyfinItem {
            id: "m1".into(),
            item_type: "Movie".into(),
            user_data: Some(crate::jellyfin::types::UserData {
                played: false,
                play_count: Some(0),
                position_ticks: Some(0),
                last_played: None,
            }),
            ..Default::default()
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let delta_res = rt.block_on(apply_userdata_guarded(
            &app_state,
            &live_video,
            &live_map,
            "m1",
            &stale_item,
            delta_epoch,
        ));
        assert_eq!(
            delta_res.unwrap(),
            UserDataGuardOutcome::ProtectedUnsent,
            "stale delta must protect unsent stop without failing delta processing"
        );
        assert!(app_state.has_unsent_local_userdata("m1"));

        let retry_epoch_before = app_state.userdata_epoch();
        init_video(&staging_video, Some(0), None);
        init_map(&staging_map, 1);

        let _ = commit_library_pair_with_rebase(
            "pub-2",
            &staging_video,
            &live_video,
            &staging_map,
            &live_map,
            false,
            &app_state,
            Some(retry_epoch_before),
        )
        .unwrap();

        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            let (pc, lp): (Option<i64>, Option<String>) = conn
                .query_row(
                    "SELECT playCount, lastPlayed FROM files WHERE idFile = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(pc, Some(1));
            assert_eq!(lp.as_deref(), Some("2027-01-01 12:00:00"));
        }

        // A later confirmed stop report clears the unsent entry so future
        // refreshes follow server state again.
        app_state.record_local_userdata_write("m1", true);
        let after_confirm_epoch = app_state.userdata_epoch();
        assert!(
            app_state
                .local_userdata_ids_to_rebase(after_confirm_epoch)
                .is_empty()
        );

        // Equivalent alias markers are cleared together on confirmation.
        app_state.record_local_userdata_write("alias1", false);
        assert!(app_state.has_unsent_local_userdata("alias1"));
        app_state.record_local_userdata_write_with_aliases(
            "m1",
            &["alias1".to_string()],
            true,
        );
        assert!(!app_state.has_unsent_local_userdata("alias1"));
        assert!(!app_state.has_unsent_local_userdata("m1"));

        // Unmapped item write returns Ok(false) so IPC never records an unsent marker.
        let skipped = schema::apply_playback(&live_video, &live_map, "missing-item", 120.0, 600.0)
            .unwrap();
        assert!(!skipped);
    }

    #[tokio::test]
    async fn apply_kodisync_alternate_item_preserves_unsent_primary_playback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let live_video = dir.path().join("MyVideos149.db");
        let staging_video = dir.path().join("MyVideos149.staging.db");
        let live_map = dir.path().join("map.db");
        let staging_map = dir.path().join("map.staging.db");

        let init_video = |path: &Path, play_count: Option<i64>, last_played: Option<&str>| {
            let (conn, _) = open_staging_db(path, None).unwrap();
            conn.execute(
                "INSERT INTO path (idPath, strPath) VALUES (1, 'http://example.invalid/')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO files (idFile, idPath, strFilename, playCount, lastPlayed) VALUES (1, 1, 'primary1.mkv', ?1, ?2)",
                rusqlite::params![play_count, last_played],
            )
            .unwrap();
            conn.execute("INSERT INTO movie (idMovie, idFile, c00) VALUES (10, 1, 'Primary')", [])
                .unwrap();
        };
        let init_map = |path: &Path| {
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('primary1', 'movie', 10, 1)",
                [],
            )
            .unwrap();
        };

        // Live primary has an unsent local stop write (playCount=1, lastPlayed set).
        init_video(&live_video, Some(1), Some("2027-01-01 12:30:00"));
        init_map(&live_map);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/Items/alt1") {
                    r#"{"Id":"alt1","Name":"Alt","Type":"Movie","PrimaryVersionId":"primary1","MediaSources":[{"Id":"primary1"}],"UserData":{"Played":false,"PlayCount":0,"PlaybackPositionTicks":0}}"#
                } else {
                    r#"{"Id":"primary1","Name":"Primary","Type":"Movie","MediaSources":[{"Id":"primary1"}],"UserData":{"Played":false,"PlayCount":0,"PlaybackPositionTicks":0}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: dir.path().to_path_buf(),
            map_db_path: live_map.clone(),
            staging_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let app_state = AppState::new();
        app_state.record_local_userdata_write("primary1", false);
        let retry_epoch_before = app_state.userdata_epoch();

        let queue_items = vec![crate::jellyfin::types::KodiSyncQueueItem {
            item_id: Some("alt1".into()),
            item_type: Some("Movie".into()),
            change_type: Some("UserDataChanged".into()),
        }];
        let res = apply_kodisync(&client, &cfg, &app_state, &queue_items).await;
        assert!(
            res.is_ok(),
            "stale alternate KodiSync delta must preserve unsent playback without failing delta_sync: {res:?}"
        );
        assert!(
            app_state.has_unsent_local_userdata("primary1"),
            "unsent marker must remain set after protected delta"
        );
        server.abort();

        // Live DB must still contain the unsent local playback state.
        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            let (pc, lp): (Option<i64>, Option<String>) = conn
                .query_row(
                    "SELECT playCount, lastPlayed FROM files WHERE idFile = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(pc, Some(1));
            assert_eq!(lp.as_deref(), Some("2027-01-01 12:30:00"));
        }

        // Subsequent upgrade retry with stale staged DB must still preserve it.
        init_video(&staging_video, Some(0), None);
        init_map(&staging_map);
        let _ = commit_library_pair_with_rebase(
            "pub-alt",
            &staging_video,
            &live_video,
            &staging_map,
            &live_map,
            false,
            &app_state,
            Some(retry_epoch_before),
        )
        .unwrap();

        let conn = rusqlite::Connection::open(&live_video).unwrap();
        let (pc, lp): (Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT playCount, lastPlayed FROM files WHERE idFile = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(pc, Some(1));
        assert_eq!(lp.as_deref(), Some("2027-01-01 12:30:00"));
    }

    #[tokio::test]
    async fn manual_resync_silent_clear_resets_library_upgrade_pending() {
        let state = AppState::new();
        let mut format_upgrade = FormatUpgradeState::default();
        format_upgrade.mark_checked_result(LibraryFormatAction::UpgradeNeeded {
            stored: 0,
            target: 1,
        });
        state.set_library_upgrade_pending(true);
        assert!(format_upgrade.pending);
        assert!(state.status_snapshot().await.library_upgrade_pending);

        clear_format_upgrade_silent(&state, &mut format_upgrade);

        assert!(!format_upgrade.pending);
        assert!(!state.status_snapshot().await.library_upgrade_pending);
    }

    #[tokio::test]
    async fn manual_resync_clears_library_upgrade_pending_on_success() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/System/Info/Public") {
                    r#"{"Id":"srv-1","ServerName":"Test"}"#
                } else if first_line.contains("/Items") {
                    r#"{"Items":[],"TotalRecordCount":0}"#
                } else {
                    r#"[]"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        let cfg = Config {
            server_url: format!("http://{addr}"),
            server_id: Some("srv-1".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let identity = LibraryIdentity {
            server_id: "srv-1".into(),
            user_id: "u1".into(),
            server_url: cfg.server_url.clone(),
        };
        let rows = vec![schema::MapEntry {
            jellyfin_id: "m1".into(),
            kind: "movie".into(),
            kodi_id: 1,
            file_id: 1,
        }];
        MapDb::rebuild_and_finalize_with_identity(
            &map_path,
            1,
            &rows,
            &[],
            false,
            "2026-01-01T00:00:00Z",
            &identity,
        )
        .unwrap();
        // Force a manual resync via pending flag while simulating a previously
        // deferred upgrade leaving `library_upgrade_pending = true`.
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        state.set_library_upgrade_pending(true);
        state.request_resync();
        // Make shrink protection allow the empty manual resync via force_rebuild.
        MapDb::set_meta(&map_path, "force_rebuild", "1").unwrap();
        MapDb::set_meta(&map_path, schema::LIBRARY_FORMAT_VERSION_META_KEY, "0").unwrap();

        let worker = tokio::spawn(run_sync_workers(client, cfg, state.clone()));
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while Instant::now() < deadline && state.status_snapshot().await.library_upgrade_pending {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let snap = state.status_snapshot().await;
        state.request_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
        server.abort();

        assert!(
            !snap.library_upgrade_pending,
            "successful manual resync must clear library_upgrade_pending"
        );
        assert_eq!(snap.library_upgrade_gen, 0);
    }

    #[tokio::test]
    async fn reconcile_pending_stopped_report_after_server_id_adoption() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hit_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let hit_count_srv = Arc::clone(&hit_count);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("POST /Sessions/Playing/Stopped") {
                    hit_count_srv.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let cfg = Config {
            server_url: format!("http://{addr}"),
            server_id: None,
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: temp.path().join("map.db"),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let endpoint_key = client.account_key();
        assert!(endpoint_key.starts_with("endpoint:"));

        let state = AppState::new();
        let write_epoch = state.record_local_userdata_write_with_aliases("m1", &[], false);
        state.record_pending_stopped_report(
            "m1",
            crate::state::PendingStoppedReport {
                item_id: "m1".into(),
                media_source_id: "m1".into(),
                play_session_id: "ps-1".into(),
                position_ticks: 120_000_000,
                duration_ticks: 600_000_000,
                play_method: "DirectPlay".into(),
                failed: false,
                next_media_type: "Movie".into(),
                account_key: endpoint_key.clone(),
                write_epoch,
            },
        );
        assert!(state.has_unsent_local_userdata("m1"));

        // Adopt a concrete server ID while retaining the endpoint fallback alias.
        client.adopt_server_identity("srv-adopted");
        assert_ne!(client.account_key(), endpoint_key);
        assert!(client.account_key_matches(&endpoint_key));

        reconcile_pending_stopped_reports(&client, &cfg, &state).await;
        server.abort();

        assert_eq!(hit_count.load(Ordering::SeqCst), 1);
        assert!(!state.has_unsent_local_userdata("m1"));
        assert!(
            state
                .pending_stopped_reports_matching(|_| true)
                .is_empty()
        );
    }

    #[test]
    fn rebase_transfers_unsent_marker_and_epoch_when_journal_removal_fails() {
        let dir = tempfile::tempdir().unwrap();
        let live_video = dir.path().join("MyVideos149.db");
        let staging_video = dir.path().join("MyVideos149.staging.db");
        let live_map = dir.path().join("map.db");
        let staging_map = dir.path().join("map.staging.db");

        let init_video = |path: &Path, play_count: i64| {
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (1, 'movie.mkv', ?1, '2027-01-01 12:00:00')",
                rusqlite::params![play_count],
            )
            .unwrap();
            conn.execute("INSERT INTO movie (idMovie, idFile) VALUES (10, 1)", [])
                .unwrap();
        };

        init_video(&live_video, 1);
        init_video(&staging_video, 0);

        {
            let conn = rusqlite::Connection::open(&live_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('A', 'movie', 10, 1)",
                [],
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&staging_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE sibling_map (sibling_id TEXT PRIMARY KEY, primary_id TEXT, source_id TEXT);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 10, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sibling_map (sibling_id, primary_id, source_id) VALUES ('A', 'B', 'src-a')",
                [],
            )
            .unwrap();
        }

        let state = AppState::new();
        let epoch_before = state.userdata_epoch();
        let write_epoch = state.record_local_userdata_write_with_aliases("A", &[], false);
        assert!(state.has_unsent_local_userdata("A"));

        FAIL_NEXT_JOURNAL_REMOVE.with(|flag| flag.set(true));
        let err = commit_library_pair_with_rebase(
            "pub-journal-fail",
            &staging_video,
            &live_video,
            &staging_map,
            &live_map,
            false,
            &state,
            Some(epoch_before),
        )
        .unwrap_err();
        assert!(matches!(err, JellyError::RecoveryPending(_)), "got {err:?}");

        assert!(!state.has_unsent_local_userdata("A"));
        assert!(state.has_unsent_local_userdata("B"));
        assert_eq!(state.last_local_userdata_write_epoch("B"), write_epoch);
    }

    #[test]
    fn rebase_prefers_newer_confirmed_canonical_write_over_older_unsent_alias() {
        let dir = tempfile::tempdir().unwrap();
        let live_video = dir.path().join("MyVideos149.db");
        let staging_video = dir.path().join("MyVideos149.staging.db");
        let live_map = dir.path().join("map.db");
        let staging_map = dir.path().join("map.staging.db");

        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (1, 'a.mkv', 0, '2027-01-01 10:00:00');
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (2, 'b.mkv', 2, '2027-01-01 12:00:00');
                 INSERT INTO movie (idMovie, idFile) VALUES (10, 1), (11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&staging_video).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (2, 'b.mkv', 0, NULL);
                 INSERT INTO movie (idMovie, idFile) VALUES (11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&live_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('A', 'movie', 10, 1);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&staging_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE sibling_map (sibling_id TEXT PRIMARY KEY, primary_id TEXT, source_id TEXT);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 11, 2);
                 INSERT INTO sibling_map (sibling_id, primary_id, source_id) VALUES ('A', 'B', 'src-a');",
            )
            .unwrap();
        }

        let state = AppState::new();
        // Unsent write on A gets epoch 1.
        let a_epoch = state.record_local_userdata_write_with_aliases("A", &[], false);
        state.record_pending_stopped_report(
            "A",
            crate::state::PendingStoppedReport {
                item_id: "A".into(),
                media_source_id: "A".into(),
                play_session_id: "ps-a".into(),
                position_ticks: 10,
                duration_ticks: 100,
                play_method: "DirectPlay".into(),
                failed: false,
                next_media_type: "Movie".into(),
                account_key: "srv|u1".into(),
                write_epoch: a_epoch,
            },
        );
        // Newer confirmed write on B gets epoch 2 BEFORE snapshot.
        let b_epoch = state.record_local_userdata_write_with_aliases("B", &[], true);
        assert!(b_epoch > a_epoch);
        let snapshot_epoch = state.userdata_epoch();

        let _ = commit_library_pair_with_rebase(
            "pub-superseded",
            &staging_video,
            &live_video,
            &staging_map,
            &live_map,
            false,
            &state,
            Some(snapshot_epoch),
        )
        .unwrap();

        let conn = rusqlite::Connection::open(&live_video).unwrap();
        let play_count: i64 = conn
            .query_row("SELECT playCount FROM files WHERE idFile = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(play_count, 2, "newer confirmed write on B must win over older unsent A");
        assert!(!state.has_unsent_local_userdata("A"));
        assert!(!state.has_unsent_local_userdata("B"));
        assert!(
            state
                .pending_stopped_reports_matching(|_| true)
                .is_empty(),
            "superseded pending stop report on A must be discarded"
        );
    }

    #[test]
    fn rebase_retains_superseded_unsent_marker_when_publication_fails() {
        let dir = tempfile::tempdir().unwrap();
        let live_video = dir.path().join("MyVideos149.db");
        let staging_video = dir.path().join("MyVideos149.staging.db");
        let live_map = dir.path().join("map.db");
        let staging_map = dir.path().join("map.staging.db");

        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (1, 'a.mkv', 0, '2027-01-01 10:00:00');
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (2, 'b.mkv', 2, '2027-01-01 12:00:00');
                 INSERT INTO movie (idMovie, idFile) VALUES (10, 1), (11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&staging_video).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (2, 'b.mkv', 0, NULL);
                 INSERT INTO movie (idMovie, idFile) VALUES (11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&live_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('A', 'movie', 10, 1);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&staging_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE sibling_map (sibling_id TEXT PRIMARY KEY, primary_id TEXT, source_id TEXT);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 11, 2);
                 INSERT INTO sibling_map (sibling_id, primary_id, source_id) VALUES ('A', 'B', 'src-a');",
            )
            .unwrap();
        }

        let state = AppState::new();
        let a_epoch = state.record_local_userdata_write_with_aliases("A", &[], false);
        state.record_pending_stopped_report(
            "A",
            crate::state::PendingStoppedReport {
                item_id: "A".into(),
                media_source_id: "A".into(),
                play_session_id: "ps-a".into(),
                position_ticks: 10,
                duration_ticks: 100,
                play_method: "DirectPlay".into(),
                failed: false,
                next_media_type: "Movie".into(),
                account_key: "srv|u1".into(),
                write_epoch: a_epoch,
            },
        );
        let b_epoch = state.record_local_userdata_write_with_aliases("B", &[], true);
        assert!(b_epoch > a_epoch);
        let snapshot_epoch = state.userdata_epoch();

        // Fail publication before swapping so the old live map (separate A and B) stays active.
        FAIL_PARENT_DIR_SYNC.with(|slot| *slot.borrow_mut() = Some(dir.path().to_path_buf()));
        let res = commit_library_pair_with_rebase(
            "pub-superseded-fail",
            &staging_video,
            &live_video,
            &staging_map,
            &live_map,
            false,
            &state,
            Some(snapshot_epoch),
        );
        FAIL_PARENT_DIR_SYNC.with(|slot| *slot.borrow_mut() = None);
        assert!(res.is_err(), "expected injected publication failure");

        assert!(
            state.has_unsent_local_userdata("A"),
            "unsent marker on A must be retained when publication fails"
        );
        assert_eq!(
            state.pending_stopped_reports_matching(|_| true).len(),
            1,
            "pending stop report on A must be retained when publication fails"
        );
    }

    #[tokio::test]
    async fn reconcile_skips_stop_report_superseded_while_earlier_post_in_flight() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sent_ids: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent_ids_srv = Arc::clone(&sent_ids);
        let first_started = Arc::new(tokio::sync::Notify::new());
        let first_started_srv = Arc::clone(&first_started);
        let release_first = Arc::new(tokio::sync::Notify::new());
        let release_first_srv = Arc::clone(&release_first);
        let server = tokio::spawn(async move {
            let mut first = true;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some(body_start) = req.find("\r\n\r\n") {
                    let body = &req[body_start + 4..];
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
                        && let Some(id) = v.get("ItemId").and_then(|x| x.as_str())
                    {
                        sent_ids_srv.lock().unwrap().push(id.to_string());
                    }
                }
                if first {
                    first = false;
                    first_started_srv.notify_one();
                    release_first_srv.notified().await;
                }
                let resp = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let cfg = Config {
            server_url: format!("http://{addr}"),
            server_id: Some("srv-1".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: temp.path().join("map.db"),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let key = client.account_key();
        let state = AppState::new();

        for id in ["item-a", "item-b"] {
            let ep = state.record_local_userdata_write_with_aliases(id, &[], false);
            state.record_pending_stopped_report(
                id,
                crate::state::PendingStoppedReport {
                    item_id: id.into(),
                    media_source_id: id.into(),
                    play_session_id: format!("ps-{id}"),
                    position_ticks: 100,
                    duration_ticks: 1000,
                    play_method: "DirectPlay".into(),
                    failed: false,
                    next_media_type: "Movie".into(),
                    account_key: key.clone(),
                    write_epoch: ep,
                },
            );
        }

        let client_task = client.clone();
        let cfg_task = cfg.clone();
        let state_task = Arc::clone(&state);
        let reconcile = tokio::spawn(async move {
            reconcile_pending_stopped_reports(&client_task, &cfg_task, &state_task).await;
        });

        // Wait until the first POST is in flight, then supersede the second item.
        first_started.notified().await;
        let remaining_id = {
            let sent = sent_ids.lock().unwrap();
            assert_eq!(sent.len(), 1);
            if sent[0] == "item-a" {
                "item-b"
            } else {
                "item-a"
            }
        };
        state.record_local_userdata_write_with_aliases(remaining_id, &[], true);
        release_first.notify_one();

        reconcile.await.unwrap();
        server.abort();

        let sent = sent_ids.lock().unwrap().clone();
        assert_eq!(
            sent.len(),
            1,
            "superseded pending stop report must not be sent; got {sent:?}"
        );
    }

    #[test]
    fn rebase_prefers_newer_confirmed_alias_over_older_unsent_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let live_video = dir.path().join("MyVideos149.db");
        let staging_video = dir.path().join("MyVideos149.staging.db");
        let live_map = dir.path().join("map.db");
        let staging_map = dir.path().join("map.staging.db");

        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (1, 'a.mkv', 3, '2027-01-01 12:00:00');
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (2, 'b.mkv', 0, '2027-01-01 10:00:00');
                 INSERT INTO movie (idMovie, idFile) VALUES (10, 1), (11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&staging_video).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);
                 CREATE TABLE movie (idMovie INTEGER PRIMARY KEY, idFile INTEGER);
                 INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (2, 'b.mkv', 0, NULL);
                 INSERT INTO movie (idMovie, idFile) VALUES (11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&live_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('A', 'movie', 10, 1);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 11, 2);",
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&staging_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE sibling_map (sibling_id TEXT PRIMARY KEY, primary_id TEXT, source_id TEXT);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 11, 2);
                 INSERT INTO sibling_map (sibling_id, primary_id, source_id) VALUES ('A', 'B', 'src-a');",
            )
            .unwrap();
        }

        let state = AppState::new();
        // Older unsent write on canonical B (epoch 1).
        let b_epoch = state.record_local_userdata_write_with_aliases("B", &[], false);
        state.record_pending_stopped_report(
            "B",
            crate::state::PendingStoppedReport {
                item_id: "B".into(),
                media_source_id: "B".into(),
                play_session_id: "ps-b".into(),
                position_ticks: 10,
                duration_ticks: 100,
                play_method: "DirectPlay".into(),
                failed: false,
                next_media_type: "Movie".into(),
                account_key: "srv|u1".into(),
                write_epoch: b_epoch,
            },
        );
        // Newer confirmed write on alias A (epoch 2).
        let a_epoch = state.record_local_userdata_write_with_aliases("A", &[], true);
        assert!(a_epoch > b_epoch);
        let snapshot_epoch = state.userdata_epoch();

        let _ = commit_library_pair_with_rebase(
            "pub-alias-wins",
            &staging_video,
            &live_video,
            &staging_map,
            &live_map,
            false,
            &state,
            Some(snapshot_epoch),
        )
        .unwrap();

        let conn = rusqlite::Connection::open(&live_video).unwrap();
        let play_count: i64 = conn
            .query_row("SELECT playCount FROM files WHERE idFile = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(play_count, 3, "newer confirmed alias A must win over older unsent B");
        assert!(!state.has_unsent_local_userdata("B"));
        assert!(
            state
                .pending_stopped_reports_matching(|_| true)
                .is_empty(),
            "superseded pending stop report on B must be removed before epoch transfer"
        );
    }

    #[tokio::test]
    async fn played_on_canonical_waits_for_in_flight_alias_stop_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let retry_started = Arc::new(tokio::sync::Notify::new());
        let retry_started_srv = Arc::clone(&retry_started);
        let release_retry = Arc::new(tokio::sync::Notify::new());
        let release_retry_srv = Arc::clone(&release_retry);
        let order: Arc<std::sync::Mutex<Vec<&'static str>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let order_srv = Arc::clone(&order);

        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let retry_started_srv = Arc::clone(&retry_started_srv);
                let release_retry_srv = Arc::clone(&release_retry_srv);
                let order_srv = Arc::clone(&order_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("POST /Sessions/Playing/Stopped") {
                        order_srv.lock().unwrap().push("retry_started");
                        retry_started_srv.notify_one();
                        release_retry_srv.notified().await;
                        order_srv.lock().unwrap().push("retry_finished");
                        let resp = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if first_line.contains("/PlayedItems/P") {
                        order_srv.lock().unwrap().push("played_request");
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        {
            let conn = rusqlite::Connection::open(&map_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE sibling_map (sibling_id TEXT PRIMARY KEY, primary_id TEXT, source_id TEXT);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('P', 'movie', 1, 1);
                 INSERT INTO sibling_map (sibling_id, primary_id, source_id) VALUES ('A', 'P', 'src-a');",
            )
            .unwrap();
        }
        let cfg = Config {
            server_url: format!("http://{addr}"),
            server_id: Some("srv-1".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: temp.path().join("db"),
            staging_dir: temp.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let key = client.account_key();
        let state = AppState::new();
        *state.library_paths.write().await = Some(crate::state::LibraryPaths {
            kodi_db_dir: cfg.kodi_db_dir.clone(),
            map_db_path: map_path.clone(),
        });

        let write_epoch = state.record_local_userdata_write_with_aliases("P", &[], false);
        state.record_pending_stopped_report(
            "P",
            crate::state::PendingStoppedReport {
                item_id: "A".into(),
                media_source_id: "A".into(),
                play_session_id: "ps-a".into(),
                position_ticks: 100,
                duration_ticks: 1000,
                play_method: "DirectPlay".into(),
                failed: false,
                next_media_type: "Movie".into(),
                account_key: key,
                write_epoch,
            },
        );

        let c_retry = client.clone();
        let cfg_retry = cfg.clone();
        let s_retry = Arc::clone(&state);
        let retry_task = tokio::spawn(async move {
            reconcile_pending_stopped_reports(&c_retry, &cfg_retry, &s_retry).await;
        });

        retry_started.notified().await;

        let c_played = client.clone();
        let s_played = Arc::clone(&state);
        let mut played_task = tokio::spawn(async move {
            crate::ipc::dispatch("PLAYED P", &c_played, &s_played).await
        });

        // PLAYED P must stay blocked on the canonical gate while alias A's retry POST is in flight.
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(120),
            &mut played_task,
        )
        .await;
        assert!(
            blocked.is_err(),
            "PLAYED P must wait for in-flight alias stop retry"
        );

        release_retry.notify_one();
        retry_task.await.unwrap();
        let played_res = played_task.await.unwrap();
        server.abort();

        assert!(played_res.is_ok(), "PLAYED P failed: {played_res:?}");
        assert_eq!(
            *order.lock().unwrap(),
            vec!["retry_started", "retry_finished", "played_request"]
        );
    }
}
