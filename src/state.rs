use crate::config::Config;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock};

#[derive(Debug, Clone, Default)]
pub struct LibraryPaths {
    pub kodi_db_dir: PathBuf,
    pub map_db_path: PathBuf,
}

#[derive(Debug, Default, Clone)]
pub struct SyncProgress {
    pub pass: String,
    pub written: u64,
    pub total: u64,
}

/// Timing knobs that the E2E harness shortens for fast, deterministic runs.
/// `Default` carries the production values used by a deployed device.
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    pub widget_now_timeout: Duration,
    pub widget_prime_timeout: Duration,
    pub widget_recommendations_timeout: Duration,
    pub ws_reconnect_initial: Duration,
    pub ws_reconnect_max: Duration,
    pub kodisync_publish_delay_secs: i64,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            widget_now_timeout: Duration::from_secs(25),
            widget_prime_timeout: Duration::from_secs(80),
            widget_recommendations_timeout: Duration::from_secs(10),
            ws_reconnect_initial: Duration::from_secs(1),
            ws_reconnect_max: Duration::from_secs(60),
            kodisync_publish_delay_secs: 5,
        }
    }
}

impl Tuning {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            widget_now_timeout: Duration::from_secs(cfg.widget_now_timeout_secs),
            widget_prime_timeout: Duration::from_secs(cfg.widget_prime_timeout_secs),
            widget_recommendations_timeout: Duration::from_secs(10),
            ws_reconnect_initial: Duration::from_millis(cfg.ws_reconnect_initial_ms),
            ws_reconnect_max: Duration::from_millis(cfg.ws_reconnect_max_ms),
            kodisync_publish_delay_secs: cfg.kodisync_publish_delay_secs,
        }
    }
}

/// Widget refresh work can be split by what drives it. `Full` also rebuilds
/// library-derived widgets (all BoxSets, People) that do not change on userdata
/// events. The derived ordering makes a queued `Full` dominate an earlier
/// `UserData` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WidgetScope {
    UserData,
    Full,
}

#[derive(Default)]
struct WidgetRefresh {
    running: bool,
    running_scope: Option<WidgetScope>,
    pending: Option<WidgetScope>,
}

/// Leadership of the widget-refresh single-flight for event-driven refreshes.
/// `complete()` hands out the next queued scope or goes idle. Dropping a
/// cancelled leader releases ownership; pending work is preserved.
pub struct WidgetRefreshLeader<'a> {
    state: &'a AppState,
    scope: WidgetScope,
    finished: bool,
}

impl WidgetRefreshLeader<'_> {
    pub fn scope(&self) -> WidgetScope {
        self.scope
    }

    /// Take the next pending scope, or go idle and wake waiters.
    pub fn complete(&mut self) -> Option<WidgetScope> {
        let next = {
            let mut st = self
                .state
                .widget_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let next = st.pending.take();
            st.running_scope = next;
            if next.is_none() {
                st.running = false;
            }
            next
        };
        match next {
            Some(scope) => {
                self.scope = scope;
                Some(scope)
            }
            None => {
                self.finished = true;
                self.state.widget_refresh_done.notify_one();
                None
            }
        }
    }
}

impl Drop for WidgetRefreshLeader<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut st = self
                .state
                .widget_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.running = false;
            st.running_scope = None;
        }
        self.state.widget_refresh_done.notify_one();
    }
}

/// Independent freshness groups for the stop-shared widget keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopWidgetGroup {
    Generic,
    Movie,
    Episode,
}

/// Keeps `WIDGET` reads blocked until an in-flight stop fast path publishes.
/// Registered by the IPC handler before it replies, then handed to the fast
/// path task so it can be released as soon as the generic keys are published.
pub struct StopRefreshGuard {
    state: Arc<AppState>,
}

impl Drop for StopRefreshGuard {
    fn drop(&mut self) {
        if self
            .state
            .stop_refresh_in_flight
            .fetch_sub(1, Ordering::SeqCst)
            == 1
        {
            self.state
                .stop_refresh_done
                .send_modify(|version| *version = version.wrapping_add(1));
        }
    }
}

/// A stop-time Continue Watching value kept authoritative over server rebuilds
/// until the server's own resume list reflects it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptimisticCw {
    /// Show this resume position for the item.
    Set { pos: i64 },
    /// Drop the item from Continue Watching (played out or barely started).
    Remove,
}

struct CwOptimisticEntry {
    value: OptimisticCw,
    /// Server position seen when the stop was recorded. A later refresh that
    /// reports a different position carries newer progress (this device or
    /// another one) and wins over the stop-time value.
    server_pos: Option<i64>,
    set_at: Instant,
}

/// How long a stop-time value stays authoritative when the server never agrees.
const CW_OPTIMISTIC_TTL: Duration = Duration::from_secs(120);
/// A fetched position this close to the optimistic one means the server caught up.
const CW_OPTIMISTIC_MATCH_SECS: i64 = 2;
/// Upper bound on pending stop-time values (idents from the local socket are
/// not otherwise rate-limited).
const CW_OPTIMISTIC_MAX_ENTRIES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LibraryUpgradeNotice {
    Succeeded {
        version: u32,
        items: u64,
    },
    Failed {
        version: u32,
        attempts: u32,
        reason: String,
    },
}

#[derive(Debug, Default, Clone)]
pub struct StatusSnapshot {
    pub online: bool,
    pub syncing: bool,
    pub last_error: Option<String>,
    pub last_full_sync: Option<String>,
    pub library_items: u64,
    pub library_gen: u64,
    pub widget_gen: u64,
    pub library_upgrade_gen: u64,
    pub library_upgrade_notice: Option<LibraryUpgradeNotice>,
    pub library_upgrade_pending: bool,
    pub needs_restart: bool,
}

struct AdmittedPlaySession {
    session_id: String,
    account_key: String,
    library_server_id: Option<String>,
    admission_server_id: Option<String>,
}

/// Failed `reporting_stopped` payload retained so `delta_sync` can retry and
/// automatically clear the corresponding unsent local userdata marker.
#[derive(Debug, Clone)]
pub struct PendingStoppedReport {
    pub item_id: String,
    pub media_source_id: String,
    pub play_session_id: String,
    pub position_ticks: i64,
    pub duration_ticks: i64,
    pub play_method: String,
    pub failed: bool,
    pub next_media_type: String,
    pub account_key: String,
    pub write_epoch: u64,
}

pub struct AppState {
    pub online: AtomicBool,
    pub playing: AtomicBool,
    pub syncing: AtomicBool,
    pub needs_restart: AtomicBool,
    pub kodi_pid: AtomicU64,
    pub library_gen: AtomicU64,
    pub last_error: RwLock<Option<String>>,
    last_error_gen: AtomicU64,
    pub last_full_sync: RwLock<Option<String>>,
    pub library_items: RwLock<u64>,
    library_upgrade_gen: AtomicU64,
    library_upgrade_notice: RwLock<Option<LibraryUpgradeNotice>>,
    library_upgrade_pending: AtomicBool,
    /// Pre-serialized JSON arrays keyed by widget name.
    pub widgets: RwLock<HashMap<String, Value>>,
    /// Stop-time Continue Watching values that outrank server rebuilds until the
    /// server's resume list reflects them.
    cw_optimistic: StdMutex<HashMap<String, CwOptimisticEntry>>,
    /// Item and playback session from the latest `started` event. A stop from a
    /// superseded session must not take over the widget cache.
    active_playback: StdMutex<Option<(String, String)>>,
    /// Latest `started` item/session, retained after playback ends so a delayed
    /// stop from a superseded session is still rejected.
    latest_playback: StdMutex<Option<(String, String)>>,
    /// Terminal playback events deferred while the library transition fence is
    /// set, kept with their original account key for replay after verification.
    deferred_terminals: StdMutex<Vec<(String, String)>>,
    /// Serializes fence clearing with terminal-event deferral so a concurrent
    /// stop cannot be queued after the queue has already been drained.
    transition_lock: StdMutex<()>,
    /// Serializes updates to the active playback session and `playing` flag.
    playback_lock: StdMutex<()>,
    /// Library server ID captured when the active session started.
    active_playback_server_id: StdMutex<Option<String>>,
    /// Play sessions issued by PLAY mapped to their admission provenance.
    admitted_sessions: StdMutex<Vec<AdmittedPlaySession>>,
    /// Recently completed play session IDs, so a delayed `started` arriving
    /// after its `stopped` cannot reactivate playback.
    ended_playback_sessions: StdMutex<Vec<String>>,
    /// Serializes session provenance recording with same-server identity binding
    /// so a session cannot be recorded after binding has already passed it.
    provenance_lock: StdMutex<()>,
    /// PlaySessionIds issued by `resolve_play` with a Transcode source.
    /// `handle_event` only invokes `stop_transcode` for sessions tracked here.
    transcode_sessions: StdMutex<std::collections::VecDeque<String>>,
    pub delta_notify: Notify,
    delta_pending: AtomicBool,
    /// Set when a full resync is requested; consumed once playback is idle and no sync runs.
    pub pending_resync: AtomicBool,
    /// Cooperative cancellation for an in-flight full sync.
    pub cancel_sync: AtomicBool,
    /// Process shutdown signal so background workers exit cleanly on SIGTERM.
    pub shutdown: AtomicBool,
    pub shutdown_notify: Notify,
    /// True while a blocking staging-to-live DB swap is in progress.
    swap_in_flight: AtomicBool,
    /// True while the library belongs to a different account/identity than the
    /// configured one, or a rebuild transition is pending. Account-bound IPC is
    /// gated and stale playback events are discarded until the pair is consistent.
    library_transition_pending: AtomicBool,
    /// Server identity discovered by a verification check that differs from
    /// the admitted account while the transition fence is pending.
    transition_identity_server_id: StdMutex<Option<String>>,
    /// Set once this process has entered an account/library transition; untagged
    /// legacy playback events are then rejected for the rest of the process so
    /// pre-switch playback can never be attributed to the new account.
    reject_untagged_playback: AtomicBool,
    /// True while publication recovery (including missing-journal durability
    /// confirmation) still needs to complete before the transition fence clears.
    publication_recovery_pending: AtomicBool,
    swap_done: Notify,
    /// Live progress of the running full sync (pass name, items written, pass total).
    pub sync_progress: StdRwLock<SyncProgress>,
    pub library_paths: RwLock<Option<LibraryPaths>>,
    pub in_flight_userdata: RwLock<HashMap<String, usize>>,
    pub userdata_epoch: AtomicU64,
    pub userdata_lock: tokio::sync::Mutex<()>,
    /// Serializes report-fetch-write for one item. Different items stay independent.
    stop_gates: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Epoch at which a local userdata update began, keyed by item id.
    userdata_begun: std::sync::Mutex<HashMap<String, u64>>,
    /// Item IDs whose local playback write completed at a given `userdata_epoch`.
    recent_local_userdata: StdMutex<HashMap<String, u64>>,
    /// Item IDs with a local playback write whose stop report failed (`stopped_ok == false`)
    /// and has not yet been superseded by a confirmed stop report or identity switch.
    unsent_local_userdata: StdMutex<std::collections::HashSet<String>>,
    /// Failed stop reports retained for automatic reconciliation in `delta_sync`.
    pending_stopped_reports: StdMutex<HashMap<String, PendingStoppedReport>>,
    /// Canonical item IDs queued for targeted userdata refresh after `PLAYED`
    /// clears an unsent marker (in case delta already advanced past it).
    pending_userdata_refresh: StdMutex<std::collections::HashSet<String>>,
    /// Single-flight bookkeeping for widget refreshes.
    widget_refresh: StdMutex<WidgetRefresh>,
    /// Wakes callers waiting for the current widget refresh leader to go idle.
    widget_refresh_done: Notify,
    /// Monotonic counter of Jellyfin `LibraryChanged` events.
    library_changed_gen: AtomicU64,
    /// Highest `LibraryChanged` generation covered by a successful Full rebuild.
    library_changed_acked: AtomicU64,
    /// Monotonic sequence assigned to each widget refresh start.
    widget_snapshot_seq: AtomicU64,
    /// Newest refresh sequence that published non-stop primary widget keys.
    widget_publish_seq: AtomicU64,
    /// Per-key watermarks for independently published auxiliary widgets.
    random_movies_seq: AtomicU64,
    movie_recommendations_seq: AtomicU64,
    random_shows_seq: AtomicU64,
    unplayed_seq: AtomicU64,
    /// Per-key watermarks for the Full-only library widgets.
    collections_seq: AtomicU64,
    cast_seq: AtomicU64,
    /// Library generation covered by each cached Full-only widget.
    collections_gen: AtomicU64,
    cast_gen: AtomicU64,
    /// Newest refresh sequence that published each stop-shared group.
    stop_generic_seq: AtomicU64,
    stop_movie_seq: AtomicU64,
    stop_episode_seq: AtomicU64,
    /// Number of in-flight stop fast-path refreshes.
    stop_refresh_in_flight: AtomicU64,
    /// Bumped when the last in-flight stop fast path finishes.
    stop_refresh_done: tokio::sync::watch::Sender<u64>,
    /// Bumped when the stop fast path publishes widget data so the Kodi service
    /// can trigger a late re-read if its first read raced the publication.
    widget_gen: AtomicU64,
    /// Timing knobs fixed at construction (no lock needed).
    tuning: Tuning,
    /// Process start, for `STATUS` uptime reporting.
    started_at: Instant,
    /// Random per-process identifier so PID reuse across reboots cannot suppress upgrade notices.
    pub instance_id: String,
}

impl AppState {
    /// Construct with production defaults. Production builds use
    /// `with_tuning` (config-driven); this constructor exists for tests.
    #[cfg(test)]
    pub fn new() -> Arc<Self> {
        Self::with_tuning(Tuning::default())
    }

    pub fn with_tuning(tuning: Tuning) -> Arc<Self> {
        Arc::new(Self {
            online: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            syncing: AtomicBool::new(false),
            needs_restart: AtomicBool::new(false),
            kodi_pid: AtomicU64::new(0),
            library_gen: AtomicU64::new(0),
            last_error: RwLock::new(None),
            last_error_gen: AtomicU64::new(0),
            last_full_sync: RwLock::new(None),
            library_items: RwLock::new(0),
            library_upgrade_gen: AtomicU64::new(0),
            library_upgrade_notice: RwLock::new(None),
            library_upgrade_pending: AtomicBool::new(false),
            widgets: RwLock::new(HashMap::new()),
            cw_optimistic: StdMutex::new(HashMap::new()),
            active_playback: StdMutex::new(None),
            latest_playback: StdMutex::new(None),
            deferred_terminals: StdMutex::new(Vec::new()),
            transition_lock: StdMutex::new(()),
            playback_lock: StdMutex::new(()),
            active_playback_server_id: StdMutex::new(None),
            admitted_sessions: StdMutex::new(Vec::new()),
            ended_playback_sessions: StdMutex::new(Vec::new()),
            provenance_lock: StdMutex::new(()),
            transcode_sessions: StdMutex::new(std::collections::VecDeque::new()),
            delta_notify: Notify::new(),
            delta_pending: AtomicBool::new(false),
            pending_resync: AtomicBool::new(false),
            cancel_sync: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
            swap_in_flight: AtomicBool::new(false),
            library_transition_pending: AtomicBool::new(false),
            transition_identity_server_id: StdMutex::new(None),
            reject_untagged_playback: AtomicBool::new(false),
            publication_recovery_pending: AtomicBool::new(false),
            swap_done: Notify::new(),
            sync_progress: StdRwLock::new(SyncProgress::default()),
            library_paths: RwLock::new(None),
            in_flight_userdata: RwLock::new(HashMap::new()),
            userdata_epoch: AtomicU64::new(0),
            userdata_lock: tokio::sync::Mutex::new(()),
            stop_gates: tokio::sync::Mutex::new(HashMap::new()),
            userdata_begun: std::sync::Mutex::new(HashMap::new()),
            recent_local_userdata: StdMutex::new(HashMap::new()),
            unsent_local_userdata: StdMutex::new(std::collections::HashSet::new()),
            pending_stopped_reports: StdMutex::new(HashMap::new()),
            pending_userdata_refresh: StdMutex::new(std::collections::HashSet::new()),
            widget_refresh: StdMutex::new(WidgetRefresh::default()),
            widget_refresh_done: Notify::new(),
            library_changed_gen: AtomicU64::new(0),
            library_changed_acked: AtomicU64::new(0),
            widget_snapshot_seq: AtomicU64::new(0),
            widget_publish_seq: AtomicU64::new(0),
            random_movies_seq: AtomicU64::new(0),
            movie_recommendations_seq: AtomicU64::new(0),
            random_shows_seq: AtomicU64::new(0),
            unplayed_seq: AtomicU64::new(0),
            collections_seq: AtomicU64::new(0),
            cast_seq: AtomicU64::new(0),
            collections_gen: AtomicU64::new(0),
            cast_gen: AtomicU64::new(0),
            stop_generic_seq: AtomicU64::new(0),
            stop_movie_seq: AtomicU64::new(0),
            stop_episode_seq: AtomicU64::new(0),
            stop_refresh_in_flight: AtomicU64::new(0),
            stop_refresh_done: tokio::sync::watch::channel(0).0,
            widget_gen: AtomicU64::new(0),
            tuning,
            started_at: Instant::now(),
            instance_id: uuid::Uuid::new_v4().simple().to_string(),
        })
    }

    pub fn record_transcode_session(&self, play_session_id: &str) {
        if play_session_id.is_empty() {
            return;
        }
        let active = self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, session)| session.clone());
        let mut sessions = self
            .transcode_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if sessions.iter().any(|s| s == play_session_id) {
            return;
        }
        if sessions.len() >= 128 {
            let evict = sessions
                .iter()
                .position(|s| Some(s.as_str()) != active.as_deref());
            if let Some(idx) = evict {
                sessions.remove(idx);
            }
            if sessions.len() >= 128 {
                return;
            }
        }
        sessions.push_back(play_session_id.to_string());
    }

    pub fn take_transcode_session(&self, play_session_id: &str) -> bool {
        if play_session_id.is_empty() {
            return false;
        }
        let mut sessions = self
            .transcode_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = sessions.iter().position(|s| s == play_session_id) {
            sessions.remove(idx);
            true
        } else {
            false
        }
    }

    pub async fn set_last_error(&self, msg: String) -> u64 {
        let mut guard = self.last_error.write().await;
        *guard = Some(msg);
        self.last_error_gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub async fn clear_last_error(&self) {
        let mut guard = self.last_error.write().await;
        *guard = None;
        self.last_error_gen.fetch_add(1, Ordering::SeqCst);
    }

    pub async fn clear_last_error_if_gen(&self, expected_gen: u64) {
        let mut guard = self.last_error.write().await;
        if self.last_error_gen.load(Ordering::SeqCst) == expected_gen {
            *guard = None;
        }
    }

    /// Timing knobs fixed at construction.
    pub fn tuning(&self) -> Tuning {
        self.tuning
    }

    /// Seconds elapsed since this `AppState` was constructed.
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Gate held across stop reporting, the follow-up item fetch, and the Kodi write.
    pub async fn stop_gate(&self, item_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.stop_gates.lock().await;
        gates
            .entry(item_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub async fn release_stop_gate(&self, item_id: &str, gate: &Arc<tokio::sync::Mutex<()>>) {
        let mut gates = self.stop_gates.lock().await;
        if Arc::strong_count(gate) == 2 {
            gates.remove(item_id);
        }
    }

    pub fn userdata_begun_epoch(&self, item_id: &str) -> u64 {
        self.userdata_begun
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(item_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn userdata_epoch(&self) -> u64 {
        self.userdata_epoch.load(Ordering::SeqCst)
    }

    pub fn record_local_userdata_write(&self, item_id: &str, stopped_ok: bool) {
        self.record_local_userdata_write_with_aliases(item_id, &[], stopped_ok);
    }

    pub fn record_local_userdata_write_with_aliases(
        &self,
        item_id: &str,
        aliases: &[String],
        stopped_ok: bool,
    ) -> u64 {
        if item_id.is_empty() {
            return 0;
        }
        let epoch = self.userdata_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.recent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(item_id.to_string(), epoch);
        let mut unsent = self
            .unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pending = self
            .pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if stopped_ok {
            unsent.remove(item_id);
            pending.remove(item_id);
            for alias in aliases {
                unsent.remove(alias);
                pending.remove(alias);
            }
        } else {
            unsent.insert(item_id.to_string());
        }
        epoch
    }

    pub fn record_pending_stopped_report(&self, canonical_id: &str, report: PendingStoppedReport) {
        if canonical_id.is_empty() {
            return;
        }
        self.pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(canonical_id.to_string(), report);
    }

    pub fn pending_stopped_reports_matching(
        &self,
        mut matches: impl FnMut(&str) -> bool,
    ) -> Vec<(String, PendingStoppedReport)> {
        self.pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, r)| matches(&r.account_key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn acknowledge_pending_stopped_report(
        &self,
        canonical_id: &str,
        write_epoch: u64,
        aliases: &[String],
    ) -> bool {
        let mut unsent = self
            .unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pending = self
            .pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.get(canonical_id).map(|r| r.write_epoch) != Some(write_epoch) {
            return false;
        }
        pending.remove(canonical_id);
        let mut cleared = unsent.remove(canonical_id);
        for alias in aliases {
            if !alias.is_empty() {
                pending.remove(alias);
                if unsent.remove(alias) {
                    cleared = true;
                }
            }
        }
        cleared
    }

    pub fn pending_stopped_report_matches_epoch(
        &self,
        canonical_id: &str,
        write_epoch: u64,
    ) -> bool {
        self.pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(canonical_id)
            .map(|r| r.write_epoch)
            == Some(write_epoch)
    }

    pub fn all_local_userdata_write_epochs(&self) -> HashMap<String, u64> {
        let mut out = self
            .recent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let unsent = self
            .unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for id in unsent.iter() {
            out.entry(id.clone()).or_insert(0);
        }
        out
    }

    /// Discard an unsent marker and pending stop report if its write epoch is
    /// strictly older than `superseded_by_epoch`.
    pub fn discard_superseded_unsent_local_userdata(
        &self,
        item_id: &str,
        superseded_by_epoch: u64,
    ) -> bool {
        let item_epoch = self
            .recent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(item_id)
            .copied()
            .unwrap_or(0);
        if item_epoch >= superseded_by_epoch {
            return false;
        }
        let mut unsent = self
            .unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pending = self
            .pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let removed_unsent = unsent.remove(item_id);
        let removed_pending = if pending
            .get(item_id)
            .is_some_and(|r| r.write_epoch < superseded_by_epoch)
        {
            pending.remove(item_id).is_some()
        } else {
            false
        };
        removed_unsent || removed_pending
    }

    /// Carry unsent playback protection and its write epoch from a former
    /// canonical item ID to the newly published canonical ID after rebase.
    pub fn transfer_unsent_local_userdata(&self, from_id: &str, to_id: &str) {
        if from_id.is_empty() || to_id.is_empty() || from_id == to_id {
            return;
        }
        let (from_epoch, to_epoch) = {
            let mut recent = self
                .recent_local_userdata
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let from_ep = recent.get(from_id).copied().unwrap_or(0);
            let to_ep = recent.get(to_id).copied().unwrap_or(0);
            if from_ep > 0 && from_ep >= to_ep {
                recent.insert(to_id.to_string(), from_ep);
            }
            (from_ep, to_ep)
        };
        let mut unsent = self
            .unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pending = self
            .pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if from_epoch < to_epoch {
            unsent.remove(from_id);
            if pending
                .get(from_id)
                .is_some_and(|r| r.write_epoch < to_epoch)
            {
                pending.remove(from_id);
            }
            return;
        }
        if unsent.remove(from_id) {
            unsent.insert(to_id.to_string());
        }
        if let Some(report) = pending.remove(from_id) {
            let should_insert = pending
                .get(to_id)
                .is_none_or(|existing| report.write_epoch >= existing.write_epoch);
            if should_insert {
                pending.insert(to_id.to_string(), report);
            }
        }
    }

    pub fn local_userdata_ids_to_rebase(&self, since_epoch: u64) -> Vec<String> {
        let mut by_id: HashMap<String, u64> = HashMap::new();
        let recent = self
            .recent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (id, epoch) in recent.iter() {
            if *epoch > since_epoch {
                by_id.insert(id.clone(), *epoch);
            }
        }
        {
            let unsent = self
                .unsent_local_userdata
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for id in unsent.iter() {
                by_id
                    .entry(id.clone())
                    .or_insert_with(|| recent.get(id).copied().unwrap_or(0));
            }
        }
        drop(recent);
        // Order oldest -> newest write epoch so when aliases converge onto a
        // single staged file, the newest protected local write wins.
        let mut out: Vec<(u64, String)> = by_id.into_iter().map(|(id, ep)| (ep, id)).collect();
        out.sort();
        out.into_iter().map(|(_, id)| id).collect()
    }

    pub fn clear_unsent_local_userdata_with_aliases(
        &self,
        item_id: &str,
        aliases: &[String],
    ) -> bool {
        let mut unsent = self
            .unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut pending = self
            .pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cleared = false;
        if !item_id.is_empty() {
            pending.remove(item_id);
            if unsent.remove(item_id) {
                cleared = true;
            }
        }
        for alias in aliases {
            if !alias.is_empty() {
                pending.remove(alias);
                if unsent.remove(alias) {
                    cleared = true;
                }
            }
        }
        cleared
    }

    pub fn queue_userdata_refresh(&self, item_id: &str) {
        if item_id.is_empty() {
            return;
        }
        self.pending_userdata_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(item_id.to_string());
    }

    pub fn take_pending_userdata_refreshes(&self) -> Vec<String> {
        let mut guard = self
            .pending_userdata_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = guard.drain().collect();
        out.sort();
        out
    }

    pub fn last_local_userdata_write_epoch(&self, item_id: &str) -> u64 {
        self.recent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(item_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn has_unsent_local_userdata(&self, item_id: &str) -> bool {
        self.unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(item_id)
    }

    pub fn clear_local_userdata_tracking(&self) {
        self.recent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.unsent_local_userdata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending_stopped_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending_userdata_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub async fn begin_local_userdata(&self, item_id: &str) {
        if item_id.is_empty() {
            return;
        }
        let _guard = self.userdata_lock.lock().await;
        {
            let mut in_flight = self.in_flight_userdata.write().await;
            *in_flight.entry(item_id.to_string()).or_insert(0) += 1;
        }
        let epoch = self.userdata_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.userdata_begun
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(item_id.to_string(), epoch);
    }

    pub async fn end_local_userdata_locked(&self, item_id: &str) {
        if item_id.is_empty() {
            return;
        }
        self.userdata_epoch.fetch_add(1, Ordering::SeqCst);
        let mut in_flight = self.in_flight_userdata.write().await;
        if let Some(cnt) = in_flight.get_mut(item_id) {
            if *cnt <= 1 {
                in_flight.remove(item_id);
            } else {
                *cnt -= 1;
            }
        }
    }

    pub async fn is_local_userdata_in_flight(&self, item_id: &str) -> bool {
        self.in_flight_userdata
            .read()
            .await
            .get(item_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    #[cfg(test)]
    pub async fn has_any_in_flight_userdata(&self) -> bool {
        !self.in_flight_userdata.read().await.is_empty()
    }

    pub fn bump_library_gen(&self) {
        self.library_gen.fetch_add(1, Ordering::SeqCst);
    }

    /// Request a full resync. Idempotent: returns true only when it was not already pending.
    pub fn request_resync(&self) -> bool {
        !self.pending_resync.swap(true, Ordering::SeqCst)
    }

    pub fn has_pending_resync(&self) -> bool {
        self.pending_resync.load(Ordering::SeqCst)
    }

    pub fn take_pending_resync(&self) -> bool {
        self.pending_resync.swap(false, Ordering::SeqCst)
    }

    pub fn mark_delta_pending(&self) {
        self.delta_pending.store(true, Ordering::SeqCst);
        self.delta_notify.notify_one();
    }

    pub fn take_delta_pending(&self) -> bool {
        self.delta_pending.swap(false, Ordering::SeqCst)
    }

    pub fn request_cancel(&self) {
        self.cancel_sync.store(true, Ordering::SeqCst);
    }

    pub fn clear_cancel(&self) {
        if !self.is_shutting_down() {
            self.cancel_sync.store(false, Ordering::SeqCst);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_sync.load(Ordering::SeqCst) || self.is_shutting_down()
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.cancel_sync.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub(crate) fn begin_db_swap(&self) {
        self.swap_in_flight.store(true, Ordering::SeqCst);
    }

    pub(crate) fn finish_db_swap(&self) {
        self.swap_in_flight.store(false, Ordering::SeqCst);
        self.swap_done.notify_waiters();
    }

    /// Wait for an in-flight blocking DB swap to finish. Keeps IPC alive during
    /// shutdown so a replacement daemon is not started while the swap runs.
    pub async fn wait_for_db_swap(&self) {
        loop {
            let notified = self.swap_done.notified();
            if !self.swap_in_flight.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    pub fn set_sync_progress(&self, pass: &str, written: u64, total: u64) {
        let mut p = self
            .sync_progress
            .write()
            .unwrap_or_else(|e| e.into_inner());
        p.pass.clear();
        p.pass.push_str(pass);
        p.written = written;
        p.total = total;
    }

    pub fn clear_sync_progress(&self) {
        let mut p = self
            .sync_progress
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *p = SyncProgress::default();
    }

    pub fn sync_progress_snapshot(&self) -> SyncProgress {
        self.sync_progress
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Marks a full sync as running; the returned guard clears the flag even on panic.
    pub fn begin_sync(&self) -> SyncingGuard<'_> {
        self.syncing.store(true, Ordering::SeqCst);
        SyncingGuard(self)
    }

    /// Record the running Kodi PID. Only clears `needs_restart` when a *new* Kodi
    /// process connects (so skin reloads in the same PID keep the restart flag).
    pub fn register_kodi_pid(&self, pid: u64) {
        if pid == 0 {
            return;
        }
        let prev = self.kodi_pid.swap(pid, Ordering::SeqCst);
        if prev != 0 && prev != pid {
            self.needs_restart.store(false, Ordering::SeqCst);
        }
    }

    pub fn set_online(&self, v: bool) {
        self.online.store(v, Ordering::SeqCst);
    }

    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }

    pub fn set_playing(&self, v: bool) {
        self.playing.store(v, Ordering::SeqCst);
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }

    pub fn set_library_transition_pending(&self, v: bool) {
        self.library_transition_pending.store(v, Ordering::SeqCst);
        if v {
            self.reject_untagged_playback.store(true, Ordering::SeqCst);
        } else {
            self.set_transition_identity_server_id(None);
        }
    }

    pub fn set_transition_identity_server_id(&self, server_id: Option<String>) {
        *self
            .transition_identity_server_id
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = server_id;
    }

    pub fn transition_identity_server_id(&self) -> Option<String> {
        self.transition_identity_server_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn library_transition_pending(&self) -> bool {
        self.library_transition_pending.load(Ordering::SeqCst)
    }

    pub fn reject_untagged_playback(&self) -> bool {
        self.reject_untagged_playback.load(Ordering::SeqCst)
    }

    pub fn set_reject_untagged_playback(&self, v: bool) {
        self.reject_untagged_playback.store(v, Ordering::SeqCst);
    }

    pub fn set_publication_recovery_pending(&self, v: bool) {
        self.publication_recovery_pending
            .store(v, Ordering::SeqCst);
    }

    pub fn publication_recovery_pending(&self) -> bool {
        self.publication_recovery_pending.load(Ordering::SeqCst)
    }

    pub fn set_library_upgrade_pending(&self, pending: bool) {
        self.library_upgrade_pending.store(pending, Ordering::SeqCst);
    }

    pub async fn record_library_upgrade_notice(&self, notice: LibraryUpgradeNotice) {
        let mut guard = self.library_upgrade_notice.write().await;
        *guard = Some(notice);
        self.library_upgrade_pending.store(false, Ordering::SeqCst);
        self.library_upgrade_gen.fetch_add(1, Ordering::SeqCst);
    }

    /// Publish full-sync completion fields and (when `upgrade_version` is `Some`)
    /// the matching `LibraryUpgradeNotice::Succeeded` under the same lock that
    /// `status_snapshot` reads, so a polling shim can never observe the bumped
    /// `library_gen`/`last_full_sync` before the upgrade notice.
    pub async fn complete_full_sync(
        &self,
        items: u64,
        full_sync_at: String,
        upgrade_version: Option<u32>,
    ) {
        let mut notice_guard = self.library_upgrade_notice.write().await;
        if let Some(version) = upgrade_version {
            *notice_guard = Some(LibraryUpgradeNotice::Succeeded { version, items });
            self.library_upgrade_pending.store(false, Ordering::SeqCst);
            self.library_upgrade_gen.fetch_add(1, Ordering::SeqCst);
        }
        *self.library_items.write().await = items;
        *self.last_full_sync.write().await = Some(full_sync_at);
        self.bump_library_gen();
    }

    pub async fn status_snapshot(&self) -> StatusSnapshot {
        let (
            needs_restart,
            library_upgrade_notice,
            library_upgrade_gen,
            library_upgrade_pending,
            last_full_sync,
            library_items,
            library_gen,
        ) = {
            let guard = self.library_upgrade_notice.read().await;
            // Read `needs_restart` before `library_upgrade_pending` (both SeqCst)
            // under the notice read lock so a snapshot that observes `needs_restart`
            // set during an upgrade also sees `library_upgrade_pending == true` or
            // the completed upgrade notice.
            let needs_restart = self.needs_restart.load(Ordering::SeqCst);
            (
                needs_restart,
                guard.clone(),
                self.library_upgrade_gen.load(Ordering::SeqCst),
                self.library_upgrade_pending.load(Ordering::SeqCst),
                self.last_full_sync.read().await.clone(),
                *self.library_items.read().await,
                self.library_gen.load(Ordering::SeqCst),
            )
        };
        StatusSnapshot {
            online: self.is_online(),
            syncing: self.syncing.load(Ordering::SeqCst),
            last_error: self.last_error.read().await.clone(),
            last_full_sync,
            library_items,
            library_gen,
            widget_gen: self.widget_gen.load(Ordering::SeqCst),
            library_upgrade_gen,
            library_upgrade_notice,
            library_upgrade_pending,
            needs_restart,
        }
    }

    pub async fn get_cw_resume_pos(&self, item_id: &str) -> Option<i64> {
        let map = self.widgets.read().await;
        for key in &["continue_watching", "resume"] {
            if let Some(cw_val) = map.get(*key)
                && let Some(arr) = cw_val.as_array()
            {
                for it in arr {
                    if cw_item_matches(it, item_id)
                        && let Some(pos) = it.get("resume_pos").and_then(|p| p.as_i64())
                    {
                        return Some(pos);
                    }
                }
            }
        }
        None
    }

    /// Optimistic in-memory update for continue_watching & resume widgets on playback stop.
    /// Eliminates network delay so home widgets are already refreshed when the user returns.
    /// The value is remembered until the server's resume list reflects it, so a
    /// rebuild that fetched before the stop cannot revert the widget.
    pub async fn optimistic_update_cw(&self, item_id: &str, pos_secs: f64, duration_secs: f64) {
        if item_id.is_empty() {
            return;
        }
        let played = duration_secs > 0.0 && (pos_secs / duration_secs) >= 0.90;
        let value = if !played && pos_secs > 10.0 {
            OptimisticCw::Set {
                pos: pos_secs as i64,
            }
        } else {
            OptimisticCw::Remove
        };
        // Patch the cached widgets and register the pending value under the same
        // widget write lock: a publisher takes the widget lock before checking
        // the marker, so it can never observe one without the other. Publishers
        // use the same widget-then-marker order.
        let mut map = self.widgets.write().await;
        let mut cached_pos = None;
        for key in &["continue_watching", "resume"] {
            if let Some(cw_val) = map.get_mut(*key)
                && let Some(arr) = cw_val.as_array_mut()
            {
                if cached_pos.is_none() {
                    cached_pos = arr
                        .iter()
                        .find(|it| cw_item_matches(it, item_id))
                        .and_then(|it| it.get("resume_pos"))
                        .and_then(Value::as_i64);
                }
                patch_cw_value(arr, item_id, value, true);
            }
        }
        // Record even when the item is not cached yet (widgets not primed, or a
        // limited list omitted it): a later refresh including it must still
        // carry the stop-time value.
        let mut entries = self
            .cw_optimistic
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A repeated stop for the same item keeps the first server baseline: the
        // cached value may already be the optimistic one.
        let server_pos = entries
            .get(item_id)
            .and_then(|entry| entry.server_pos)
            .or(cached_pos);
        if entries.len() >= CW_OPTIMISTIC_MAX_ENTRIES && !entries.contains_key(item_id) {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.set_at)
                .map(|(id, _)| id.clone());
            if let Some(id) = oldest {
                entries.remove(&id);
            }
        }
        entries.insert(
            item_id.to_string(),
            CwOptimisticEntry {
                value,
                server_pos,
                set_at: Instant::now(),
            },
        );
    }

    /// True while a stop-time Continue Watching value is pending.
    pub fn has_cw_optimistic(&self) -> bool {
        !self
            .cw_optimistic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Overlay pending stop-time values on a freshly fetched Continue Watching
    /// array. `server_resume` maps the ids the server still reports as in
    /// progress to their positions; a value resolves once that data shows newer
    /// progress than the stop did. The merged widget list is not evidence — it
    /// drops items through per-series deduplication and its 20-item cap.
    pub fn apply_cw_optimistic(&self, cw: &mut Value, server_resume: &HashMap<String, i64>) {
        let Some(arr) = cw.as_array_mut() else {
            return;
        };
        let mut entries = self
            .cw_optimistic
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, entry| entry.set_at.elapsed() < CW_OPTIMISTIC_TTL);
        let mut resolved = Vec::new();
        for (item_id, entry) in entries.iter() {
            let server_moved = match (entry.server_pos, server_resume.get(item_id)) {
                // The server reports a different position: newer progress (from
                // this device or another one) is authoritative.
                (Some(before), Some(now)) => (*now - before).abs() > CW_OPTIMISTIC_MATCH_SECS,
                // Without a baseline (the stop hit an uncached item) only an
                // exact match proves the server already has the stop position.
                (None, Some(now)) => match entry.value {
                    OptimisticCw::Set { pos } => {
                        (*now - pos).abs() <= CW_OPTIMISTIC_MATCH_SECS
                    }
                    OptimisticCw::Remove => false,
                },
                // Absent from the resume list is not confirmation: that list is
                // limited, and a later page may still carry the old position.
                (_, None) => false,
            };
            if server_moved {
                resolved.push(item_id.clone());
            } else {
                // Keep the published order: `sort_ts` is server data, so
                // promoting here would break the list's sort contract.
                patch_cw_value(arr, item_id, entry.value, false);
            }
        }
        for item_id in resolved {
            entries.remove(&item_id);
        }
    }

    /// Hand authority for an item back to server reports (playback restarted).
    pub fn clear_cw_optimistic(&self, item_id: &str) {
        self.cw_optimistic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(item_id);
    }

    fn push_ended_session(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let mut ended = self
            .ended_playback_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !ended.iter().any(|id| id == session_id) {
            if ended.len() >= 32 {
                ended.remove(0);
            }
            ended.push(session_id.to_string());
        }
    }

    pub fn mark_playback_session_ended(&self, session_id: &str) {
        let _guard = self
            .playback_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.push_ended_session(session_id);
    }

    pub fn begin_playback_session_if_not_ended(
        &self,
        item_id: &str,
        session_id: &str,
        library_server_id: Option<&str>,
    ) -> bool {
        let _guard = self
            .playback_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !session_id.is_empty()
            && self
                .ended_playback_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|id| id == session_id)
        {
            return false;
        }
        if !item_id.is_empty() {
            self.clear_cw_optimistic(item_id);
            let entry = Some((item_id.to_string(), session_id.to_string()));
            *self
                .active_playback
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = entry.clone();
            *self
                .latest_playback
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = entry;
            *self
                .active_playback_server_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                library_server_id.map(str::to_string);
        }
        self.playing.store(true, Ordering::SeqCst);
        true
    }

    pub fn playback_session_ended(&self, session_id: &str) -> bool {
        if session_id.is_empty() {
            return false;
        }
        self.ended_playback_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|id| id == session_id)
    }

    pub fn record_admitted_play_session(
        &self,
        session_id: &str,
        account_key: &str,
        library_server_id: Option<&str>,
    ) {
        let _provenance = self
            .provenance_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.push_admitted_play_session(
            session_id,
            account_key,
            library_server_id,
            library_server_id,
        );
    }

    /// Resolve the library server ID and record the session under the same
    /// lock used by binding, so binding either sees this session or the later
    /// resolution sees the published identity.
    pub fn record_admitted_play_session_with_library(
        &self,
        session_id: &str,
        account_key: &str,
        resolve_library_server_id: impl FnOnce() -> Option<String>,
        admission_server_id: Option<&str>,
    ) -> Option<String> {
        let _provenance = self
            .provenance_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let resolved = resolve_library_server_id();
        let library_server_id = match (resolved.as_deref(), admission_server_id) {
            (Some(library), Some(admission)) if library == admission => resolved.clone(),
            _ => None,
        };
        self.push_admitted_play_session(
            session_id,
            account_key,
            library_server_id.as_deref(),
            admission_server_id,
        );
        library_server_id
    }

    fn push_admitted_play_session(
        &self,
        session_id: &str,
        account_key: &str,
        library_server_id: Option<&str>,
        admission_server_id: Option<&str>,
    ) {
        if account_key.is_empty() || session_id.is_empty() {
            return;
        }
        let mut sessions = self
            .admitted_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if sessions.len() >= 32 {
            sessions.remove(0);
        }
        sessions.push(AdmittedPlaySession {
            session_id: session_id.to_string(),
            account_key: account_key.to_string(),
            library_server_id: library_server_id.map(str::to_string),
            admission_server_id: admission_server_id.map(str::to_string),
        });
    }

    pub fn admitted_session_provenance(
        &self,
        session_id: &str,
    ) -> Option<(String, Option<String>)> {
        if session_id.is_empty() {
            return None;
        }
        self.admitted_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .find(|session| session.session_id == session_id)
            .map(|session| (session.account_key.clone(), session.library_server_id.clone()))
    }

    /// Bind playback sessions admitted under the endpoint fallback key (before
    /// any library identity existed) to the same server resolved by publication.
    pub fn bind_unbound_playback_provenance(&self, server_id: &str) -> Vec<String> {
        if server_id.is_empty() {
            return Vec::new();
        }
        let _provenance = self
            .provenance_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bound_sessions: Vec<String> = {
            let mut sessions = self
                .admitted_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut bound = Vec::new();
            for session in sessions.iter_mut() {
                if session.library_server_id.is_none()
                    && session.account_key.starts_with("endpoint:")
                    && session.admission_server_id.as_deref() == Some(server_id)
                {
                    session.library_server_id = Some(server_id.to_string());
                    bound.push(session.session_id.clone());
                }
            }
            bound
        };
        if bound_sessions.is_empty() {
            return bound_sessions;
        }
        let active_session = self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, sid)| sid.clone());
        if active_session.is_some_and(|sid| bound_sessions.contains(&sid)) {
            let mut active_server_id = self
                .active_playback_server_id
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if active_server_id.is_none() {
                *active_server_id = Some(server_id.to_string());
            }
        }
        bound_sessions
    }

    /// Atomically record a new playback session and mark playback active.
    pub fn begin_playback_session(
        &self,
        item_id: &str,
        session_id: &str,
        library_server_id: Option<&str>,
    ) {
        let _guard = self
            .playback_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !item_id.is_empty() {
            self.clear_cw_optimistic(item_id);
            let entry = Some((item_id.to_string(), session_id.to_string()));
            *self
                .active_playback
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = entry.clone();
            *self
                .latest_playback
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = entry;
            *self
                .active_playback_server_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                library_server_id.map(str::to_string);
        }
        self.playing.store(true, Ordering::SeqCst);
    }

    /// Server ID captured when the matching active session started.
    pub fn active_playback_server_id(
        &self,
        item_id: &str,
        session_id: &str,
    ) -> Option<Option<String>> {
        let active = self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match active.as_ref() {
            Some((active_item, active_session))
                if active_item == item_id && active_session == session_id =>
            {
                Some(
                    self.active_playback_server_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone(),
                )
            }
            _ => None,
        }
    }

    /// Atomically clear the matching active session and mark playback idle.
    /// Returns false when a newer session is active (playback state is kept).
    pub fn end_playback_session(&self, item_id: &str, session_id: &str) -> bool {
        let _guard = self
            .playback_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut active = self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let matches = if item_id.is_empty() {
            active.is_none()
        } else {
            match active.as_ref() {
                Some((active_item, active_session)) => {
                    active_item == item_id
                        && (active_session.is_empty()
                            || session_id.is_empty()
                            || active_session == session_id)
                }
                None => true,
            }
        };
        self.push_ended_session(session_id);
        if matches {
            *active = None;
            *self
                .active_playback_server_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            self.playing.store(false, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Atomically clear a fenced terminal event's exact active session and mark
    /// playback idle. A non-matching (newer) session leaves `playing` set.
    pub fn end_fenced_playback(&self, item_id: &str, session_id: &str) -> bool {
        let _guard = self
            .playback_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut active = self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let matches = matches!(
            active.as_ref(),
            Some((active_item, active_session))
                if active_item == item_id && active_session == session_id
        );
        self.push_ended_session(session_id);
        if matches {
            *active = None;
            *self
                .active_playback_server_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            self.playing.store(false, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Remember the session a `started` event announced and drop any stop-time
    /// authority left over from the previous session.
    pub fn begin_playback(&self, item_id: &str, session_id: &str) {
        if item_id.is_empty() {
            return;
        }
        self.clear_cw_optimistic(item_id);
        let entry = Some((item_id.to_string(), session_id.to_string()));
        *self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = entry.clone();
        *self
            .latest_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = entry;
    }

    /// False when a newer playback session for this item has already started, so
    /// a late stop from the superseded session cannot take over the widgets.
    /// Stops without a session id (older shims) are always accepted.
    pub fn stop_is_current(&self, item_id: &str, session_id: &str) -> bool {
        let active = self
            .latest_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match active.as_ref() {
            Some((active_item, active_session))
                if active_item == item_id
                    && !active_session.is_empty()
                    && !session_id.is_empty() =>
            {
                active_session == session_id
            }
            _ => true,
        }
    }

    /// Retain a terminal playback event if the identity fence is still set.
    /// Returns false when the fence cleared concurrently, so the caller can
    /// process the event normally instead of queuing it after the drain.
    pub fn defer_terminal_if_fenced(&self, account_key: &str, raw: &str) -> bool {
        if account_key.is_empty() || raw.is_empty() {
            return false;
        }
        let _guard = self
            .transition_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.library_transition_pending.load(Ordering::SeqCst) {
            return false;
        }
        let mut deferred = self
            .deferred_terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if deferred.len() >= 16 {
            deferred.remove(0);
        }
        deferred.push((account_key.to_string(), raw.to_string()));
        true
    }

    /// Clear the transition fence and atomically take any deferred terminal
    /// events for replay after identity verification.
    pub fn clear_transition_and_take_deferred(&self) -> Vec<(String, String)> {
        let _guard = self
            .transition_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.library_transition_pending
            .store(false, Ordering::SeqCst);
        *self
            .transition_identity_server_id
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        std::mem::take(
            &mut *self
                .deferred_terminals
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    #[cfg(test)]
    pub fn take_deferred_terminals(&self) -> Vec<(String, String)> {
        std::mem::take(
            &mut *self
                .deferred_terminals
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// True only when a previously accepted `started` event matches this
    /// item/session pair; used to clear local playback state for a fenced
    /// terminal event without reporting it to Jellyfin.
    pub fn active_playback_matches(&self, item_id: &str, session_id: &str) -> bool {
        let active = self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match active.as_ref() {
            Some((active_item, active_session)) if active_item == item_id => {
                active_session == session_id
            }
            _ => false,
        }
    }

    pub fn end_playback(&self, item_id: &str, session_id: &str) {
        let mut active = self
            .active_playback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((active_item, active_session)) = active.as_ref()
            && active_item == item_id
            && (active_session.is_empty()
                || session_id.is_empty()
                || active_session == session_id)
        {
            *active = None;
        }
    }

    /// Number of pending stop-time values (bounded by the admission cap).
    #[cfg(any(test, feature = "test-util"))]
    pub fn cw_optimistic_len(&self) -> usize {
        self.cw_optimistic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Age a pending entry so the TTL rule is testable without sleeping.
    #[cfg(test)]
    pub fn backdate_cw_optimistic(&self, item_id: &str, age: Duration) {
        let mut entries = self
            .cw_optimistic
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(item_id)
            && let Some(set_at) = Instant::now().checked_sub(age)
        {
            entry.set_at = set_at;
        }
    }

    /// Elect the caller as the widget-refresh leader, or merge the request into
    /// the pending scope when a refresh is already running. Only the leader
    /// performs network work; dropping the returned guard releases leadership,
    /// so a cancelled or aborted leader cannot wedge the shared state.
    pub async fn begin_widget_refresh(
        &self,
        scope: WidgetScope,
    ) -> Option<WidgetRefreshLeader<'_>> {
        let mut st = self
            .widget_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if st.running {
            st.pending = Some(st.pending.map_or(scope, |pending| pending.max(scope)));
            return None;
        }
        let scope = st
            .pending
            .take()
            .map_or(scope, |pending| pending.max(scope));
        st.running = true;
        st.running_scope = Some(scope);
        Some(WidgetRefreshLeader {
            state: self,
            scope,
            finished: false,
        })
    }

    /// Record a Jellyfin `LibraryChanged` event so the next delta refresh rebuilds
    /// library-derived widgets too. Acknowledged only when a Full rebuild
    /// publishes successfully.
    pub fn mark_library_changed(&self) {
        self.library_changed_gen.fetch_add(1, Ordering::SeqCst);
    }

    pub fn library_changed_gen(&self) -> u64 {
        self.library_changed_gen.load(Ordering::SeqCst)
    }

    pub fn has_library_changed(&self) -> bool {
        self.library_changed_gen.load(Ordering::SeqCst)
            > self.library_changed_acked.load(Ordering::SeqCst)
    }

    /// Acknowledge every `LibraryChanged` event up to `generation`. Newer events
    /// that arrived while the rebuild was running remain pending.
    pub fn ack_library_changed(&self, generation: u64) {
        self.library_changed_acked
            .fetch_max(generation, Ordering::SeqCst);
    }

    /// Sequence assigned to a widget refresh at start time. Later-started
    /// refreshes publish newer snapshots.
    pub fn next_widget_snapshot(&self) -> u64 {
        self.widget_snapshot_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// True when `seq` is the newest refresh that started for this stop group.
    /// Callers hold the widget map write lock; advancing one group never rejects
    /// an older result for another group.
    pub fn publish_stop_snapshot(&self, seq: u64, group: StopWidgetGroup) -> bool {
        let watermark = match group {
            StopWidgetGroup::Generic => &self.stop_generic_seq,
            StopWidgetGroup::Movie => &self.stop_movie_seq,
            StopWidgetGroup::Episode => &self.stop_episode_seq,
        };
        seq > watermark.fetch_max(seq, Ordering::SeqCst)
    }

    /// Publish non-stop primary widget keys only when no newer-started refresh
    /// has already done so. A manual refresh can run concurrently with a
    /// background refresh; the later start wins.
    pub fn publish_widget_seq(&self, seq: u64) -> bool {
        seq >= self.widget_publish_seq.fetch_max(seq, Ordering::SeqCst)
    }

    /// Auxiliary widgets publish independently: a newer pass that only wrote
    /// primary keys must not block an older pass's successful auxiliary result.
    pub fn publish_random_movies_seq(&self, seq: u64) -> bool {
        seq >= self.random_movies_seq.fetch_max(seq, Ordering::SeqCst)
    }

    pub fn publish_movie_recommendations_seq(&self, seq: u64) -> bool {
        seq >= self.movie_recommendations_seq.fetch_max(seq, Ordering::SeqCst)
    }

    pub fn publish_random_shows_seq(&self, seq: u64) -> bool {
        seq >= self.random_shows_seq.fetch_max(seq, Ordering::SeqCst)
    }

    pub fn publish_unplayed_seq(&self, seq: u64) -> bool {
        seq >= self.unplayed_seq.fetch_max(seq, Ordering::SeqCst)
    }

    /// `collections` and `cast` are Full-only and independently fetched. A
    /// UserData run never touches them, and a failed fetch must not advance
    /// their watermark. A later-started pass cannot replace cached data with an
    /// older library generation.
    pub fn publish_collections_seq(&self, seq: u64, generation: u64) -> bool {
        self.publish_library_seq(
            &self.collections_seq,
            &self.collections_gen,
            seq,
            generation,
        )
    }

    pub fn publish_cast_seq(&self, seq: u64, generation: u64) -> bool {
        self.publish_library_seq(&self.cast_seq, &self.cast_gen, seq, generation)
    }

    fn publish_library_seq(
        &self,
        seq_watermark: &AtomicU64,
        generation_watermark: &AtomicU64,
        seq: u64,
        generation: u64,
    ) -> bool {
        if generation < generation_watermark.load(Ordering::SeqCst) {
            return false;
        }
        if seq >= seq_watermark.fetch_max(seq, Ordering::SeqCst) {
            generation_watermark.fetch_max(generation, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Library generation covered by the cached `collections` entry.
    pub fn collections_generation(&self) -> u64 {
        self.collections_gen.load(Ordering::SeqCst)
    }

    /// Library generation covered by the cached `cast` entry.
    pub fn cast_generation(&self) -> u64 {
        self.cast_gen.load(Ordering::SeqCst)
    }

    /// Marks a stop fast-path refresh in flight so `WIDGET` reads wait for its
    /// publication instead of racing it. Call this before replying to the stop
    /// event; the returned guard owns the state so it can move into the task.
    pub fn begin_stop_refresh(state: &Arc<Self>) -> StopRefreshGuard {
        state.stop_refresh_in_flight.fetch_add(1, Ordering::SeqCst);
        StopRefreshGuard {
            state: Arc::clone(state),
        }
    }

    pub async fn wait_for_stop_refresh(&self) {
        let mut rx = self.stop_refresh_done.subscribe();
        loop {
            if self.stop_refresh_in_flight.load(Ordering::SeqCst) == 0 {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub fn bump_widget_gen(&self) {
        self.widget_gen.fetch_add(1, Ordering::SeqCst);
    }
}

fn cw_item_matches(item: &Value, item_id: &str) -> bool {
    item.get("plugin_url")
        .and_then(Value::as_str)
        .and_then(plugin_item_id)
        .is_some_and(|id| id == item_id)
}

/// The `id` query parameter of a widget's plugin URL — the item identity.
fn plugin_item_id(url: &str) -> Option<&str> {
    url.split_once('?')?
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix("id="))
}

/// Apply one stop-time value to a Continue Watching array. `promote` moves the
/// item to the front (the immediate in-memory update treats it as most recent).
/// Returns whether the item was there to update.
fn patch_cw_value(
    arr: &mut Vec<Value>,
    item_id: &str,
    value: OptimisticCw,
    promote: bool,
) -> bool {
    let Some(idx) = arr.iter().position(|it| cw_item_matches(it, item_id)) else {
        return false;
    };
    let mut item = arr.remove(idx);
    match value {
        OptimisticCw::Set { pos } => {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("resume_pos".into(), serde_json::json!(pos));
            }
            if promote {
                arr.insert(0, item);
            } else {
                arr.insert(idx, item);
            }
        }
        OptimisticCw::Remove => {}
    }
    true
}

/// RAII guard: clears `syncing` when dropped, including during a panic unwind.
pub struct SyncingGuard<'a>(&'a AppState);

impl Drop for SyncingGuard<'_> {
    fn drop(&mut self) {
        self.0.syncing.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuning_default_is_the_production_values() {
        let t = Tuning::default();
        assert_eq!(t.widget_now_timeout, Duration::from_secs(25));
        assert_eq!(t.widget_prime_timeout, Duration::from_secs(80));
        assert_eq!(t.widget_recommendations_timeout, Duration::from_secs(10));
        assert_eq!(t.ws_reconnect_initial, Duration::from_millis(1000));
        assert_eq!(t.ws_reconnect_max, Duration::from_millis(60_000));
        assert_eq!(t.kodisync_publish_delay_secs, 5);
    }

    #[test]
    fn tuning_from_config_maps_fields() {
        let cfg = Config {
            widget_now_timeout_secs: 1,
            widget_prime_timeout_secs: 2,
            ws_reconnect_initial_ms: 3,
            ws_reconnect_max_ms: 4,
            kodisync_publish_delay_secs: 0,
            ..Config::default()
        };
        let t = Tuning::from_config(&cfg);
        assert_eq!(t.widget_now_timeout, Duration::from_secs(1));
        assert_eq!(t.widget_prime_timeout, Duration::from_secs(2));
        assert_eq!(t.widget_recommendations_timeout, Duration::from_secs(10));
        assert_eq!(t.ws_reconnect_initial, Duration::from_millis(3));
        assert_eq!(t.ws_reconnect_max, Duration::from_millis(4));
        assert_eq!(t.kodisync_publish_delay_secs, 0);
    }

    #[tokio::test]
    async fn optimistic_update_cw_updates_and_moves_to_front() {
        let state = AppState::new();
        let items = serde_json::json!([
            { "title": "Show A", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 100 },
            { "title": "Show B", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id2", "resume_pos": 50 }
        ]);
        state
            .widgets
            .write()
            .await
            .insert("continue_watching".into(), items);

        state.optimistic_update_cw("id2", 500.0, 1800.0).await;

        let map = state.widgets.read().await;
        let cw = map.get("continue_watching").unwrap().as_array().unwrap();
        assert_eq!(cw[0]["title"], "Show B");
        assert_eq!(cw[0]["resume_pos"], 500);
        assert_eq!(cw[1]["title"], "Show A");
    }

    #[tokio::test]
    async fn optimistic_update_cw_removes_played() {
        let state = AppState::new();
        let items = serde_json::json!([
            { "title": "Show A", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 100 }
        ]);
        state
            .widgets
            .write()
            .await
            .insert("continue_watching".into(), items);

        state.optimistic_update_cw("id1", 1750.0, 1800.0).await;

        let map = state.widgets.read().await;
        let cw = map.get("continue_watching").unwrap().as_array().unwrap();
        assert_eq!(cw.len(), 0);
    }

    fn cw_payload() -> Value {
        serde_json::json!([
            { "title": "Show A", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 1234 },
            { "title": "Show B", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id2", "resume_pos": 50 }
        ])
    }

    fn server_resume(pairs: &[(&str, i64)]) -> HashMap<String, i64> {
        pairs.iter().map(|(id, pos)| (id.to_string(), *pos)).collect()
    }

    async fn state_after_stop(item_id: &str, pos: f64, duration: f64) -> Arc<AppState> {
        let state = AppState::new();
        state
            .widgets
            .write()
            .await
            .insert("continue_watching".into(), cw_payload());
        state.optimistic_update_cw(item_id, pos, duration).await;
        state
    }

    #[tokio::test]
    async fn optimistic_cw_overlay_survives_a_stale_publish() {
        let state = state_after_stop("id1", 30.0, 100.0).await;

        // A rebuild that fetched before the stop publishes the stale 1234.
        let mut fetched = cw_payload();
        state.apply_cw_optimistic(
            &mut fetched,
            &server_resume(&[("id1", 1234), ("id2", 50)]),
        );

        let arr = fetched.as_array().unwrap();
        assert_eq!(arr[0]["title"], "Show A");
        assert_eq!(arr[0]["resume_pos"].as_i64(), Some(30));
        assert!(state.has_cw_optimistic(), "server has not caught up yet");
    }

    #[tokio::test]
    async fn optimistic_cw_overlay_resolves_once_the_server_catches_up() {
        let state = state_after_stop("id1", 30.0, 100.0).await;

        let mut caught_up = serde_json::json!([
            { "title": "Show A", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 31 }
        ]);
        state.apply_cw_optimistic(
            &mut caught_up,
            &server_resume(&[("id1", 31), ("id2", 50)]),
        );
        assert!(!state.has_cw_optimistic());
        assert_eq!(caught_up[0]["resume_pos"].as_i64(), Some(31));

        // With the overlay resolved, stale server data wins again.
        let mut stale = cw_payload();
        state.apply_cw_optimistic(&mut stale, &server_resume(&[("id1", 1234)]));
        assert_eq!(stale[0]["resume_pos"].as_i64(), Some(1234));
    }

    #[tokio::test]
    async fn optimistic_cw_overlay_keeps_the_published_order() {
        let state = AppState::new();
        state.widgets.write().await.insert(
            "continue_watching".into(),
            serde_json::json!([
                { "title": "Show B", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id2", "resume_pos": 50 },
                { "title": "Show A", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 1234 }
            ]),
        );
        state.optimistic_update_cw("id1", 30.0, 100.0).await;

        // The immediate update promotes, but a publish keeps its own sorting.
        let mut fetched = serde_json::json!([
            { "title": "Show B", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id2", "resume_pos": 50 },
            { "title": "Show A", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 1234 }
        ]);
        state.apply_cw_optimistic(
            &mut fetched,
            &server_resume(&[("id1", 1234), ("id2", 50)]),
        );

        let arr = fetched.as_array().unwrap();
        assert_eq!(arr[0]["title"], "Show B");
        assert_eq!(arr[1]["title"], "Show A");
        assert_eq!(arr[1]["resume_pos"].as_i64(), Some(30));
    }

    #[tokio::test]
    async fn optimistic_cw_overlay_survives_an_omitted_item() {
        let state = state_after_stop("id1", 30.0, 100.0).await;

        // The merged widget list drops items through per-series dedupe and its
        // 20-item cap, so absence there is not confirmation the server dropped it.
        let mut omitted = serde_json::json!([]);
        state.apply_cw_optimistic(&mut omitted, &HashMap::new());
        assert!(state.has_cw_optimistic());

        // The item re-enters a later stale list and still carries the stop value.
        let mut stale = cw_payload();
        state.apply_cw_optimistic(&mut stale, &server_resume(&[("id1", 1234)]));
        assert_eq!(stale[0]["resume_pos"].as_i64(), Some(30));
    }

    #[tokio::test]
    async fn optimistic_cw_removal_survives_a_stale_publish() {
        let state = state_after_stop("id1", 95.0, 100.0).await;

        let mut fetched = cw_payload();
        state.apply_cw_optimistic(
            &mut fetched,
            &server_resume(&[("id1", 1234), ("id2", 50)]),
        );

        let titles: Vec<_> = fetched
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["title"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(titles, vec!["Show B".to_string()]);
        assert!(state.has_cw_optimistic());

        // Absence from the resume list does not confirm the removal; the marker
        // stays until expiry or a playback start.
        let mut empty = serde_json::json!([]);
        state.apply_cw_optimistic(&mut empty, &HashMap::new());
        assert!(state.has_cw_optimistic());
    }

    #[tokio::test]
    async fn optimistic_cw_overlay_matches_the_exact_item_id() {
        // `id10` first: substring matching would select it for a stop on `id1`.
        let items = serde_json::json!([
            { "title": "Ten", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id10", "resume_pos": 500 },
            { "title": "One", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 1234 }
        ]);
        let state = AppState::new();
        state
            .widgets
            .write()
            .await
            .insert("continue_watching".into(), items.clone());
        state.optimistic_update_cw("id1", 30.0, 100.0).await;

        let mut fetched = items.clone();
        state.apply_cw_optimistic(
            &mut fetched,
            &server_resume(&[("id1", 1234), ("id10", 500)]),
        );
        let arr = fetched.as_array().unwrap();
        let one = arr.iter().find(|it| it["title"] == "One").unwrap();
        let ten = arr.iter().find(|it| it["title"] == "Ten").unwrap();
        assert_eq!(one["resume_pos"].as_i64(), Some(30));
        assert_eq!(
            ten["resume_pos"].as_i64(),
            Some(500),
            "id10 must not match a stop for id1"
        );

        // Removal must be exact too.
        state.optimistic_update_cw("id1", 95.0, 100.0).await;
        let mut fetched = items;
        state.apply_cw_optimistic(
            &mut fetched,
            &server_resume(&[("id1", 1234), ("id10", 500)]),
        );
        let titles: Vec<_> = fetched
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["title"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(titles, vec!["Ten".to_string()]);
    }

    #[tokio::test]
    async fn optimistic_cw_yields_to_newer_server_progress() {
        let state = state_after_stop("id1", 30.0, 100.0).await;

        // Another device resumed and advanced the server position: that is newer
        // progress and wins over the stop-time value.
        let mut fetched = serde_json::json!([
            { "title": "Show A", "plugin_url": "plugin://plugin.video.jellykodi/?mode=play&id=id1", "resume_pos": 600 }
        ]);
        state.apply_cw_optimistic(&mut fetched, &server_resume(&[("id1", 600)]));

        assert!(!state.has_cw_optimistic());
        assert_eq!(fetched[0]["resume_pos"].as_i64(), Some(600));
    }

    #[tokio::test]
    async fn optimistic_cw_removal_yields_to_newer_server_progress() {
        let state = state_after_stop("id1", 95.0, 100.0).await;

        // The completed item reappears as in progress on another device.
        let mut fetched = cw_payload();
        state.apply_cw_optimistic(
            &mut fetched,
            &server_resume(&[("id1", 600), ("id2", 50)]),
        );

        assert!(!state.has_cw_optimistic());
        assert!(
            fetched
                .as_array()
                .unwrap()
                .iter()
                .any(|it| it["title"] == "Show A")
        );
    }

    #[tokio::test]
    async fn optimistic_cw_resolves_when_an_uncached_stop_reaches_the_server() {
        let state = AppState::new();
        state.optimistic_update_cw("id1", 30.0, 100.0).await;

        let mut fetched = serde_json::json!([]);
        state.apply_cw_optimistic(&mut fetched, &server_resume(&[("id1", 30)]));
        assert!(!state.has_cw_optimistic());
    }

    #[tokio::test]
    async fn optimistic_cw_entries_are_bounded() {
        let state = AppState::new();
        for i in 0..(CW_OPTIMISTIC_MAX_ENTRIES + 8) {
            state
                .optimistic_update_cw(&format!("id-{i}"), 30.0, 100.0)
                .await;
        }
        assert_eq!(state.cw_optimistic_len(), CW_OPTIMISTIC_MAX_ENTRIES);
    }

    #[tokio::test]
    async fn playback_start_clears_the_stop_time_value() {
        let state = state_after_stop("id1", 30.0, 100.0).await;
        assert!(state.has_cw_optimistic());

        state.begin_playback("id1", "session-2");

        assert!(!state.has_cw_optimistic());
        assert!(state.stop_is_current("id1", "session-2"));
        assert!(!state.stop_is_current("id1", "session-1"));
    }

    #[test]
    fn stop_from_a_superseded_session_is_not_current() {
        let state = AppState::new();
        assert!(
            state.stop_is_current("id1", "session-1"),
            "no playback registered yet"
        );

        state.begin_playback("id1", "session-1");
        assert!(state.stop_is_current("id1", "session-1"));
        assert!(state.stop_is_current("id2", "session-2"), "other items are independent");
        assert!(state.stop_is_current("id1", ""), "older shims omit the session");

        state.begin_playback("id1", "session-2");
        assert!(!state.stop_is_current("id1", "session-1"));
    }

    #[test]
    fn playback_state_updates_are_atomic_across_sessions() {
        let state = AppState::new();
        state.begin_playback_session("id1", "s1", Some("srv-a"));
        assert!(state.is_playing());
        assert!(state.end_playback_session("id1", "s1"));
        assert!(!state.is_playing());

        state.begin_playback_session("id1", "s1", None);
        state.begin_playback_session("id1", "s2", Some("srv-b"));
        assert!(!state.end_playback_session("id1", "s1"));
        assert!(
            state.is_playing(),
            "a superseded terminal event must not clear playing"
        );
        assert!(!state.end_fenced_playback("id1", "s1"));
        assert!(state.is_playing());
        assert!(state.end_fenced_playback("id1", "s2"));
        assert!(!state.is_playing());
    }

    #[test]
    fn defer_terminal_if_fenced_is_atomic_with_fence_clear() {
        let state = AppState::new();
        state.set_library_transition_pending(true);
        assert!(state.defer_terminal_if_fenced("srv|u1", "raw"));
        let events = state.clear_transition_and_take_deferred();
        assert_eq!(events, vec![("srv|u1".into(), "raw".into())]);
        assert!(!state.defer_terminal_if_fenced("srv|u1", "late"));
        assert!(state.take_deferred_terminals().is_empty());
    }

    #[test]
    fn active_playback_matches_requires_the_exact_session_id() {
        let state = AppState::new();
        state.begin_playback("id1", "session-1");
        assert!(state.active_playback_matches("id1", "session-1"));
        assert!(
            !state.active_playback_matches("id1", ""),
            "an empty incoming session must not clear a session with an ID"
        );
        assert!(!state.active_playback_matches("id2", "session-1"));

        state.begin_playback("id2", "");
        assert!(state.active_playback_matches("id2", ""));
        assert!(!state.active_playback_matches("id2", "session-2"));
    }

    #[test]
    fn delayed_stop_from_a_superseded_session_is_rejected_after_current_ends() {
        let state = AppState::new();
        state.begin_playback("id1", "session-1");
        state.begin_playback("id1", "session-2");
        state.end_playback("id1", "session-2");
        assert!(state.stop_is_current("id1", "session-2"));
        assert!(
            !state.stop_is_current("id1", "session-1"),
            "a delayed stop from the superseded session must still be rejected"
        );
    }

    #[tokio::test]
    async fn optimistic_cw_is_recorded_before_the_item_is_cached() {
        let state = AppState::new();

        state.optimistic_update_cw("id1", 30.0, 100.0).await;
        assert!(
            state.has_cw_optimistic(),
            "an unprimed stop still records the value"
        );

        let mut fetched = cw_payload();
        state.apply_cw_optimistic(
            &mut fetched,
            &server_resume(&[("id1", 1234), ("id2", 50)]),
        );
        assert_eq!(fetched[0]["resume_pos"].as_i64(), Some(30));
    }

    #[tokio::test]
    async fn clearing_the_optimistic_cw_returns_authority_to_the_server() {
        let state = state_after_stop("id1", 30.0, 100.0).await;

        state.clear_cw_optimistic("id1");

        let mut fetched = cw_payload();
        state.apply_cw_optimistic(&mut fetched, &server_resume(&[("id1", 1234)]));
        assert_eq!(fetched[0]["resume_pos"].as_i64(), Some(1234));
        assert!(!state.has_cw_optimistic());
    }

    #[tokio::test]
    async fn optimistic_cw_overlay_expires_after_the_ttl() {
        let state = state_after_stop("id1", 30.0, 100.0).await;

        state.backdate_cw_optimistic("id1", CW_OPTIMISTIC_TTL);

        let mut fetched = cw_payload();
        state.apply_cw_optimistic(&mut fetched, &server_resume(&[("id1", 1234)]));
        assert_eq!(fetched[0]["resume_pos"].as_i64(), Some(1234));
        assert!(!state.has_cw_optimistic());
    }

    #[test]
    fn needs_restart_clears_only_on_new_kodi_pid() {
        let state = AppState::new();
        state.register_kodi_pid(100);
        state.needs_restart.store(true, Ordering::SeqCst);

        // Skin reload in the same Kodi PID keeps needs_restart set.
        state.register_kodi_pid(100);
        assert!(state.needs_restart.load(Ordering::SeqCst));

        // Actual Kodi restart (new PID) clears needs_restart.
        state.register_kodi_pid(200);
        assert!(!state.needs_restart.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn local_userdata_coordination_tracks_in_flight_and_completed_mutations() {
        let state = AppState::new();
        let gen0 = state.userdata_epoch();
        assert!(!state.is_local_userdata_in_flight("ep1").await);

        state.begin_local_userdata("ep1").await;
        assert!(state.is_local_userdata_in_flight("ep1").await);
        assert_ne!(state.userdata_epoch(), gen0);

        let _guard = state.userdata_lock.lock().await;
        state.end_local_userdata_locked("ep1").await;
        assert!(!state.is_local_userdata_in_flight("ep1").await);
        assert_ne!(state.userdata_epoch(), gen0);
    }

    #[test]
    fn request_resync_is_idempotent_and_consumed_once() {
        let state = AppState::new();
        assert!(state.request_resync());
        assert!(!state.request_resync(), "second request is not new");
        assert!(state.has_pending_resync());
        assert!(state.take_pending_resync());
        assert!(!state.has_pending_resync());
        assert!(!state.take_pending_resync());
    }

    #[test]
    fn syncing_guard_clears_flag_on_drop() {
        let state = AppState::new();
        {
            let _guard = state.begin_sync();
            assert!(state.syncing.load(Ordering::SeqCst));
        }
        assert!(!state.syncing.load(Ordering::SeqCst));
    }

    #[test]
    fn syncing_guard_clears_flag_while_unwinding() {
        let state = AppState::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.begin_sync();
            panic!("boom");
        }));
        assert!(result.is_err());
        assert!(!state.syncing.load(Ordering::SeqCst));
    }

    #[test]
    fn sync_progress_round_trips_and_clears() {
        let state = AppState::new();
        state.set_sync_progress("episodes", 120, 5000);
        let p = state.sync_progress_snapshot();
        assert_eq!(p.pass, "episodes");
        assert_eq!(p.written, 120);
        assert_eq!(p.total, 5000);
        state.clear_sync_progress();
        let p = state.sync_progress_snapshot();
        assert_eq!(p.pass, "");
        assert_eq!(p.written, 0);
        assert_eq!(p.total, 0);
    }

    #[test]
    fn cancel_flag_toggles() {
        let state = AppState::new();
        assert!(!state.is_cancelled());
        state.request_cancel();
        assert!(state.is_cancelled());
        state.clear_cancel();
        assert!(!state.is_cancelled());
    }

    #[tokio::test]
    async fn shutdown_cancellation_survives_clear_cancel() {
        let state = AppState::new();
        state.request_shutdown();
        assert!(state.is_shutting_down());
        assert!(state.is_cancelled());
        state.clear_cancel();
        assert!(state.is_cancelled(), "shutdown must keep cancellation set");
    }

    #[test]
    fn cancellation_observes_shutdown_when_clear_cancel_races() {
        let state = AppState::new();
        state.request_shutdown();
        // Outcome when clear_cancel() read shutdown==false and then stored
        // cancel_sync=false after request_shutdown() set both flags.
        state.cancel_sync.store(false, Ordering::SeqCst);
        assert!(state.is_shutting_down());
        assert!(
            state.is_cancelled(),
            "cancellation must include the shutdown flag"
        );
    }

    #[test]
    fn transcode_session_limit_preserves_active_session() {
        let state = AppState::new();
        state.begin_playback("item-active", "active-ps");
        state.record_transcode_session("active-ps");
        for i in 0..127 {
            state.record_transcode_session(&format!("stale-{i}"));
        }
        state.record_transcode_session("newest");

        assert!(state.take_transcode_session("active-ps"));
        assert!(state.take_transcode_session("newest"));
        assert!(!state.take_transcode_session("stale-0"));
        assert!(state.take_transcode_session("stale-1"));
    }

    #[tokio::test]
    async fn wait_for_db_swap_wakes_when_swap_finishes() {
        let state = AppState::new();
        state.begin_db_swap();
        let waiter = tokio::spawn({
            let state = Arc::clone(&state);
            async move { state.wait_for_db_swap().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        state.finish_db_swap();
        waiter.await.unwrap();
        state.wait_for_db_swap().await;
    }

    #[tokio::test]
    async fn widget_refresh_elects_one_leader_and_keeps_strongest_pending_scope() {
        let state = AppState::new();

        let mut leader = state
            .begin_widget_refresh(WidgetScope::UserData)
            .await
            .expect("first caller leads");
        assert_eq!(leader.scope(), WidgetScope::UserData);

        // Requests while a refresh runs are merged; a weaker request cannot downgrade.
        assert!(
            state
                .begin_widget_refresh(WidgetScope::UserData)
                .await
                .is_none()
        );
        assert!(
            state
                .begin_widget_refresh(WidgetScope::Full)
                .await
                .is_none()
        );
        assert!(
            state
                .begin_widget_refresh(WidgetScope::UserData)
                .await
                .is_none()
        );

        assert_eq!(leader.complete(), Some(WidgetScope::Full));
        assert_eq!(leader.complete(), None);
        drop(leader);

        // Idle again: the next caller becomes the leader.
        let next = state.begin_widget_refresh(WidgetScope::UserData).await;
        assert!(next.is_some());
    }

    #[tokio::test]
    async fn dropping_widget_leader_releases_and_preserves_pending() {
        let state = AppState::new();
        let leader = state
            .begin_widget_refresh(WidgetScope::UserData)
            .await
            .expect("leader");
        assert!(
            state
                .begin_widget_refresh(WidgetScope::Full)
                .await
                .is_none()
        );

        // A cancelled/dropped leader must not wedge the shared state; pending
        // work is preserved for the next caller.
        drop(leader);

        let mut replacement = state
            .begin_widget_refresh(WidgetScope::UserData)
            .await
            .expect("replacement leads");
        assert_eq!(replacement.scope(), WidgetScope::Full);
        assert_eq!(replacement.complete(), None);
    }

    #[test]
    fn widget_publication_ordering_rejects_older_concurrent_runs() {
        let state = AppState::new();
        let older = state.next_widget_snapshot();
        let newer = state.next_widget_snapshot();

        assert!(state.publish_widget_seq(newer));
        assert!(!state.publish_widget_seq(older));
        // Later phases of the same run may still publish.
        assert!(state.publish_widget_seq(newer));
        let newest = state.next_widget_snapshot();
        assert!(state.publish_widget_seq(newest));
    }

    #[test]
    fn userdata_publication_does_not_shadow_auxiliary_or_full_only_widgets() {
        let state = AppState::new();
        let older = state.next_widget_snapshot();
        let userdata_seq = state.next_widget_snapshot();

        // A newer UserData pass publishes primary keys...
        assert!(state.publish_widget_seq(userdata_seq));
        // ...but it must not block an older pass's auxiliary or Full-only keys.
        assert!(state.publish_random_movies_seq(older));
        assert!(state.publish_movie_recommendations_seq(older));
        assert!(state.publish_random_shows_seq(older));
        assert!(state.publish_unplayed_seq(older));
        assert!(state.publish_collections_seq(older, 0));
        assert!(state.publish_cast_seq(older, 0));

        // A newer pass for the same key still supersedes the older result.
        let newer = state.next_widget_snapshot();
        assert!(state.publish_random_movies_seq(newer));
        assert!(!state.publish_random_movies_seq(older));
        assert!(state.publish_movie_recommendations_seq(newer));
        assert!(!state.publish_movie_recommendations_seq(older));
        assert!(state.publish_collections_seq(newer, 0));
        assert!(!state.publish_collections_seq(older, 0));
        assert!(state.publish_cast_seq(newer, 0));
        assert!(!state.publish_cast_seq(older, 0));
    }

    #[test]
    fn library_writes_with_older_generations_cannot_replace_newer_cached_data() {
        let state = AppState::new();
        let older = state.next_widget_snapshot();
        let newer = state.next_widget_snapshot();

        assert!(state.publish_collections_seq(older, 1));
        assert_eq!(state.collections_generation(), 1);
        // A later-started pass that fetched before the library change must not
        // replace data that already covers the newer generation.
        assert!(!state.publish_collections_seq(newer, 0));
        assert_eq!(state.collections_generation(), 1);

        assert!(state.publish_cast_seq(older, 1));
        assert!(!state.publish_cast_seq(newer, 0));
        assert_eq!(state.cast_generation(), 1);

        let newest = state.next_widget_snapshot();
        assert!(state.publish_collections_seq(newest, 2));
        assert!(state.publish_cast_seq(newest, 2));
        assert_eq!(state.collections_generation(), 2);
        assert_eq!(state.cast_generation(), 2);
    }

    #[test]
    fn library_changed_acknowledges_only_observed_generations() {
        let state = AppState::new();
        assert!(!state.has_library_changed());

        state.mark_library_changed();
        let first = state.library_changed_gen();
        assert!(state.has_library_changed());
        state.ack_library_changed(first);
        assert!(!state.has_library_changed());

        // A newer event during a rebuild stays pending, and a stale ack cannot clear it.
        state.mark_library_changed();
        assert!(state.has_library_changed());
        state.ack_library_changed(first);
        assert!(state.has_library_changed());
        state.ack_library_changed(state.library_changed_gen());
        assert!(!state.has_library_changed());
    }

    #[test]
    fn stop_snapshot_ordering_is_per_group() {
        let state = AppState::new();
        let older = state.next_widget_snapshot();
        let newer = state.next_widget_snapshot();

        assert!(state.publish_stop_snapshot(newer, StopWidgetGroup::Movie));
        assert!(!state.publish_stop_snapshot(older, StopWidgetGroup::Movie));
        // Other groups are independent: a Movie publication must not block them.
        assert!(state.publish_stop_snapshot(older, StopWidgetGroup::Episode));
        assert!(state.publish_stop_snapshot(older, StopWidgetGroup::Generic));
    }

    #[tokio::test]
    async fn widget_reads_wait_for_an_in_flight_stop_refresh() {
        let state = AppState::new();
        let guard = AppState::begin_stop_refresh(&state);

        let waiter_state = Arc::clone(&state);
        let task = tokio::spawn(async move { waiter_state.wait_for_stop_refresh().await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!task.is_finished());

        drop(guard);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn last_error_gen_prevents_stale_retry_from_clearing_newer_identical_error() {
        let state = AppState::new();
        let gen1 = state.set_last_error("timeout".into()).await;
        let gen2 = state.set_last_error("timeout".into()).await;
        assert_ne!(gen1, gen2);

        // Older retry must not clear the newer error even with identical text.
        state.clear_last_error_if_gen(gen1).await;
        assert_eq!(state.last_error.read().await.as_deref(), Some("timeout"));

        // Matching generation clears it.
        state.clear_last_error_if_gen(gen2).await;
        assert!(state.last_error.read().await.is_none());
    }

    #[test]
    fn admission_mismatch_keeps_session_unbound() {
        let state = AppState::new();
        state.record_admitted_play_session_with_library(
            "ps",
            "endpoint:http://jf.test|u1",
            || Some("srv-b".into()),
            Some("srv-a"),
        );
        assert_eq!(
            state.admitted_session_provenance("ps"),
            Some(("endpoint:http://jf.test|u1".into(), None)),
            "a publication between probe and recording must not bind the session"
        );
    }

    #[test]
    fn concurrent_stop_and_start_never_leave_playback_active() {
        use std::sync::{Arc, Barrier};
        for _ in 0..200 {
            let state = AppState::new();
            let barrier = Arc::new(Barrier::new(2));
            let start_state = Arc::clone(&state);
            let start_barrier = Arc::clone(&barrier);
            let starter = std::thread::spawn(move || {
                start_barrier.wait();
                start_state.begin_playback_session_if_not_ended("id", "session", None);
            });
            let stop_state = Arc::clone(&state);
            let stop_barrier = Arc::clone(&barrier);
            let stopper = std::thread::spawn(move || {
                stop_barrier.wait();
                stop_state.mark_playback_session_ended("session");
                stop_state.end_playback_session("id", "session");
            });
            starter.join().unwrap();
            stopper.join().unwrap();
            assert!(
                !state.is_playing(),
                "a stopped session must not remain active after both events"
            );
        }
    }

    #[tokio::test]
    async fn library_upgrade_notice_starts_empty_and_increments_gen() {
        let state = AppState::new();
        let initial = state.status_snapshot().await;
        assert_eq!(initial.library_upgrade_gen, 0);
        assert_eq!(initial.library_upgrade_notice, None);

        let succeeded = LibraryUpgradeNotice::Succeeded {
            version: 1,
            items: 42,
        };
        state.record_library_upgrade_notice(succeeded.clone()).await;
        let after_ok = state.status_snapshot().await;
        assert_eq!(after_ok.library_upgrade_gen, 1);
        assert_eq!(after_ok.library_upgrade_notice, Some(succeeded));

        let failed = LibraryUpgradeNotice::Failed {
            version: 1,
            attempts: 3,
            reason: "boom".into(),
        };
        state.record_library_upgrade_notice(failed.clone()).await;
        let after_fail = state.status_snapshot().await;
        assert_eq!(after_fail.library_upgrade_gen, 2);
        assert_eq!(after_fail.library_upgrade_notice, Some(failed));
        assert!(!after_fail.library_upgrade_pending);

        // Coherent snapshot across upgrade start + restart flag.
        state.set_library_upgrade_pending(true);
        state.needs_restart.store(true, Ordering::SeqCst);
        let during_upgrade = state.status_snapshot().await;
        assert!(during_upgrade.library_upgrade_pending);
        assert!(during_upgrade.needs_restart);

        // Manual clear resets pending flag while preserving needs_restart.
        state.set_library_upgrade_pending(false);
        let after_clear = state.status_snapshot().await;
        assert!(!after_clear.library_upgrade_pending);
        assert!(after_clear.needs_restart);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_snapshot_never_exposes_restart_without_pending_during_upgrade_start() {
        for _ in 0..2000 {
            let state = AppState::new();
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let writer_state = Arc::clone(&state);
            let reader_state = Arc::clone(&state);
            let writer_barrier = Arc::clone(&barrier);
            let reader_barrier = Arc::clone(&barrier);
            let writer = tokio::spawn(async move {
                writer_barrier.wait().await;
                writer_state.set_library_upgrade_pending(true);
                writer_state.needs_restart.store(true, Ordering::SeqCst);
            });
            let reader = tokio::spawn(async move {
                reader_barrier.wait().await;
                let snap = reader_state.status_snapshot().await;
                assert!(
                    !(snap.needs_restart
                        && !snap.library_upgrade_pending
                        && snap.library_upgrade_gen == 0),
                    "observed needs_restart=true with library_upgrade_pending=false before notice"
                );
            });
            let (w, r) = tokio::join!(writer, reader);
            w.unwrap();
            r.unwrap();
        }
    }
}
