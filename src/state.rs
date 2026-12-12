use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex as StdMutex, RwLock as StdRwLock};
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

/// Widget refresh work can be split by what drives it. `Full` also rebuilds
/// library-derived widgets (all BoxSets, People) that do not change on userdata
/// events. The derived ordering makes a queued `Full` dominate an earlier
/// `UserData` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WidgetScope {
    UserData,
    Full,
}

type WidgetWaiter = (
    WidgetScope,
    u64,
    tokio::sync::oneshot::Sender<Result<(), String>>,
);

#[derive(Default)]
struct WidgetRefresh {
    running: bool,
    running_scope: Option<WidgetScope>,
    /// Start sequence of the active run.
    running_seq: u64,
    pending: Option<WidgetScope>,
    /// Callers blocked until a run that started after registration covers them.
    /// `(required_scope, registered_after_seq, sender)`.
    waiters: Vec<WidgetWaiter>,
}

/// Resolve waiters whose scope is covered by a run that started after they
/// registered. An in-flight run that started before registration cannot prove
/// the requested data is fresh.
fn take_covered_waiters(
    st: &mut WidgetRefresh,
    scope: WidgetScope,
    run_seq: u64,
) -> Vec<tokio::sync::oneshot::Sender<Result<(), String>>> {
    let mut resolved = Vec::new();
    let mut remaining = Vec::new();
    for (required, after_seq, tx) in st.waiters.drain(..) {
        if required <= scope && after_seq < run_seq {
            resolved.push(tx);
        } else {
            remaining.push((required, after_seq, tx));
        }
    }
    st.waiters = remaining;
    resolved
}

/// Result of asking the coordinator to refresh now.
pub enum WidgetRefreshWait<'a> {
    /// This caller owns the refresh and must run it.
    Leader(WidgetRefreshLeader<'a>),
    /// A covering refresh run completed and resolved this caller.
    Waited(Result<(), String>),
}

/// Leadership of the widget-refresh single-flight. `complete()` publishes the
/// run's outcome to covered waiters and hands out the next queued scope.
/// Dropping a cancelled leader releases ownership and fails its waiters so they
/// can retry; pending work is preserved.
pub struct WidgetRefreshLeader<'a> {
    state: &'a AppState,
    scope: WidgetScope,
    seq: u64,
    finished: bool,
}

impl WidgetRefreshLeader<'_> {
    pub fn scope(&self) -> WidgetScope {
        self.scope
    }

    /// Resolve waiters covered by this run, then take the next pending scope or
    /// go idle. Returns the next scope to run.
    pub fn complete(&mut self, outcome: Result<(), String>) -> Option<WidgetScope> {
        let (next, seq, resolved) = {
            let mut st = self
                .state
                .widget_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let resolved = take_covered_waiters(&mut st, self.scope, self.seq);
            let next = st.pending.take();
            st.running_scope = next;
            let seq = match next {
                Some(_) => {
                    let seq = self.state.next_run_seq();
                    st.running_seq = seq;
                    seq
                }
                None => {
                    st.running = false;
                    st.running_seq = 0;
                    0
                }
            };
            (next, seq, resolved)
        };
        for tx in resolved {
            let _ = tx.send(outcome.clone());
        }
        match next {
            Some(scope) => {
                self.scope = scope;
                self.seq = seq;
                Some(scope)
            }
            None => {
                self.finished = true;
                self.state.widget_refresh_done.notify_one();
                None
            }
        }
    }

    /// Resolve waiters covered by this run and release leadership, preserving
    /// queued work. Returns true when pending work remains for a background
    /// drainer.
    pub fn finish(mut self, outcome: Result<(), String>) -> bool {
        let (resolved, pending) = {
            let mut st = self
                .state
                .widget_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let resolved = take_covered_waiters(&mut st, self.scope, self.seq);
            st.running = false;
            st.running_scope = None;
            st.running_seq = 0;
            (resolved, st.pending.is_some())
        };
        for tx in resolved {
            let _ = tx.send(outcome.clone());
        }
        self.finished = true;
        self.state.widget_refresh_done.notify_one();
        pending
    }
}

impl Drop for WidgetRefreshLeader<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let resolved = {
            let mut st = self
                .state
                .widget_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.running = false;
            st.running_scope = None;
            st.running_seq = 0;
            std::mem::take(&mut st.waiters)
                .into_iter()
                .map(|(_, _, tx)| tx)
                .collect::<Vec<_>>()
        };
        for tx in resolved {
            let _ = tx.send(Err("widget refresh cancelled".into()));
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

#[derive(Debug, Default, Clone)]
pub struct StatusSnapshot {
    pub online: bool,
    pub syncing: bool,
    pub last_error: Option<String>,
    pub last_full_sync: Option<String>,
    pub library_items: u64,
    pub library_gen: u64,
    pub widget_gen: u64,
    pub needs_restart: bool,
}

pub struct AppState {
    pub online: AtomicBool,
    pub playing: AtomicBool,
    pub syncing: AtomicBool,
    pub needs_restart: AtomicBool,
    pub kodi_pid: AtomicU64,
    pub library_gen: AtomicU64,
    pub last_error: RwLock<Option<String>>,
    pub last_full_sync: RwLock<Option<String>>,
    pub library_items: RwLock<u64>,
    /// Pre-serialized JSON arrays keyed by widget name.
    pub widgets: RwLock<HashMap<String, Value>>,
    pub delta_notify: Notify,
    /// Set when a full resync is requested; consumed once playback is idle and no sync runs.
    pub pending_resync: AtomicBool,
    /// Cooperative cancellation for an in-flight full sync.
    pub cancel_sync: AtomicBool,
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
    /// Monotonic sequence assigned to each refresh run start (waiter ordering).
    widget_run_seq: AtomicU64,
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
}

impl AppState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            online: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            syncing: AtomicBool::new(false),
            needs_restart: AtomicBool::new(false),
            kodi_pid: AtomicU64::new(0),
            library_gen: AtomicU64::new(0),
            last_error: RwLock::new(None),
            last_full_sync: RwLock::new(None),
            library_items: RwLock::new(0),
            widgets: RwLock::new(HashMap::new()),
            delta_notify: Notify::new(),
            pending_resync: AtomicBool::new(false),
            cancel_sync: AtomicBool::new(false),
            sync_progress: StdRwLock::new(SyncProgress::default()),
            library_paths: RwLock::new(None),
            in_flight_userdata: RwLock::new(HashMap::new()),
            userdata_epoch: AtomicU64::new(0),
            userdata_lock: tokio::sync::Mutex::new(()),
            stop_gates: tokio::sync::Mutex::new(HashMap::new()),
            userdata_begun: std::sync::Mutex::new(HashMap::new()),
            widget_refresh: StdMutex::new(WidgetRefresh::default()),
            widget_refresh_done: Notify::new(),
            library_changed_gen: AtomicU64::new(0),
            library_changed_acked: AtomicU64::new(0),
            widget_snapshot_seq: AtomicU64::new(0),
            widget_run_seq: AtomicU64::new(0),
            stop_generic_seq: AtomicU64::new(0),
            stop_movie_seq: AtomicU64::new(0),
            stop_episode_seq: AtomicU64::new(0),
            stop_refresh_in_flight: AtomicU64::new(0),
            stop_refresh_done: tokio::sync::watch::channel(0).0,
            widget_gen: AtomicU64::new(0),
        })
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

    pub fn request_cancel(&self) {
        self.cancel_sync.store(true, Ordering::SeqCst);
    }

    pub fn clear_cancel(&self) {
        self.cancel_sync.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_sync.load(Ordering::SeqCst)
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

    pub async fn status_snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            online: self.is_online(),
            syncing: self.syncing.load(Ordering::SeqCst),
            last_error: self.last_error.read().await.clone(),
            last_full_sync: self.last_full_sync.read().await.clone(),
            library_items: *self.library_items.read().await,
            library_gen: self.library_gen.load(Ordering::SeqCst),
            widget_gen: self.widget_gen.load(Ordering::SeqCst),
            needs_restart: self.needs_restart.load(Ordering::SeqCst),
        }
    }

    pub async fn get_cw_resume_pos(&self, item_id: &str) -> Option<i64> {
        let map = self.widgets.read().await;
        for key in &["continue_watching", "resume"] {
            if let Some(cw_val) = map.get(*key)
                && let Some(arr) = cw_val.as_array()
            {
                for it in arr {
                    if it
                        .get("plugin_url")
                        .and_then(|u| u.as_str())
                        .map(|u| u.contains(item_id))
                        .unwrap_or(false)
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
    pub async fn optimistic_update_cw(&self, item_id: &str, pos_secs: f64, duration_secs: f64) {
        if item_id.is_empty() {
            return;
        }
        let mut map = self.widgets.write().await;
        for key in &["continue_watching", "resume"] {
            if let Some(cw_val) = map.get_mut(*key)
                && let Some(arr) = cw_val.as_array_mut()
                && let Some(idx) = arr.iter().position(|it| {
                    it.get("plugin_url")
                        .and_then(|u| u.as_str())
                        .map(|u| u.contains(item_id))
                        .unwrap_or(false)
                })
            {
                let mut item = arr.remove(idx);
                let played = duration_secs > 0.0 && (pos_secs / duration_secs) >= 0.90;
                if !played && pos_secs > 10.0 {
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("resume_pos".into(), serde_json::json!(pos_secs as i64));
                    }
                    arr.insert(0, item);
                }
            }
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
        let seq = self.next_run_seq();
        st.running = true;
        st.running_scope = Some(scope);
        st.running_seq = seq;
        Some(WidgetRefreshLeader {
            state: self,
            scope,
            seq,
            finished: false,
        })
    }

    /// Become the leader only if work is already queued. Used by a background
    /// drainer that must not invent extra refresh work.
    pub async fn begin_widget_refresh_pending(&self) -> Option<WidgetRefreshLeader<'_>> {
        let mut st = self
            .widget_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if st.running {
            return None;
        }
        let scope = st.pending.take()?;
        let seq = self.next_run_seq();
        st.running = true;
        st.running_scope = Some(scope);
        st.running_seq = seq;
        Some(WidgetRefreshLeader {
            state: self,
            scope,
            seq,
            finished: false,
        })
    }

    /// Register this request with the coordinator. If idle, the caller becomes
    /// the leader; otherwise it queues a new run and blocks until a run that
    /// started *after* registration covers its scope.
    pub async fn begin_widget_refresh_wait(&self, scope: WidgetScope) -> WidgetRefreshWait<'_> {
        let rx = {
            let mut st = self
                .widget_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !st.running {
                let scope = st
                    .pending
                    .take()
                    .map_or(scope, |pending| pending.max(scope));
                let seq = self.next_run_seq();
                st.running = true;
                st.running_scope = Some(scope);
                st.running_seq = seq;
                return WidgetRefreshWait::Leader(WidgetRefreshLeader {
                    state: self,
                    scope,
                    seq,
                    finished: false,
                });
            }
            // A run that started before this request cannot prove freshness, so
            // queue a covering run even when the current scope would suffice.
            st.pending = Some(st.pending.map_or(scope, |pending| pending.max(scope)));
            let after_seq = st.running_seq;
            let (tx, rx) = tokio::sync::oneshot::channel();
            st.waiters.push((scope, after_seq, tx));
            rx
        };
        match rx.await {
            Ok(outcome) => WidgetRefreshWait::Waited(outcome),
            Err(_) => WidgetRefreshWait::Waited(Err("widget refresh cancelled".into())),
        }
    }

    fn next_run_seq(&self) -> u64 {
        self.widget_run_seq.fetch_add(1, Ordering::SeqCst) + 1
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

        assert_eq!(leader.complete(Ok(())), Some(WidgetScope::Full));
        assert_eq!(leader.complete(Ok(())), None);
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

        // A cancelled/dropped leader must not wedge the shared state.
        drop(leader);

        let mut replacement = state
            .begin_widget_refresh_pending()
            .await
            .expect("replacement takes the pending work");
        assert_eq!(replacement.scope(), WidgetScope::Full);
        assert_eq!(replacement.complete(Ok(())), None);
        assert!(state.begin_widget_refresh_pending().await.is_none());
    }

    #[tokio::test]
    async fn widget_refresh_wait_resolves_after_a_covering_run() {
        let state = AppState::new();
        let mut leader = state
            .begin_widget_refresh(WidgetScope::UserData)
            .await
            .expect("leader");

        let waiter_state = Arc::clone(&state);
        let waiter = tokio::spawn(async move {
            match waiter_state
                .begin_widget_refresh_wait(WidgetScope::Full)
                .await
            {
                WidgetRefreshWait::Leader(leader) => (leader.scope(), false),
                WidgetRefreshWait::Waited(result) => {
                    result.unwrap();
                    (WidgetScope::Full, true)
                }
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "waiter must block");

        // The running UserData scope does not cover Full, so it queues Full.
        assert_eq!(leader.complete(Ok(())), Some(WidgetScope::Full));
        assert!(
            !waiter.is_finished(),
            "must not resolve before the covering run"
        );

        assert_eq!(leader.complete(Ok(())), None);
        assert_eq!(waiter.await.unwrap(), (WidgetScope::Full, true));
    }

    #[tokio::test]
    async fn widget_refresh_wait_ignores_a_run_started_before_registration() {
        let state = AppState::new();
        let mut leader = state
            .begin_widget_refresh(WidgetScope::Full)
            .await
            .expect("leader");

        let waiter_state = Arc::clone(&state);
        let waiter = tokio::spawn(async move {
            match waiter_state
                .begin_widget_refresh_wait(WidgetScope::Full)
                .await
            {
                WidgetRefreshWait::Leader(_) => false,
                WidgetRefreshWait::Waited(result) => result.is_ok(),
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // The in-flight Full run started before registration, so it cannot
        // satisfy a request that needs fresher data; a new Full run is queued.
        assert_eq!(leader.complete(Ok(())), Some(WidgetScope::Full));
        assert!(
            !waiter.is_finished(),
            "an earlier run must not satisfy the request"
        );
        assert_eq!(leader.complete(Ok(())), None);
        assert!(waiter.await.unwrap());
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
}
