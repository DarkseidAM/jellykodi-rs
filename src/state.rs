use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{Notify, RwLock};

#[derive(Debug, Clone, Default)]
pub struct LibraryPaths {
    pub kodi_db_dir: PathBuf,
    pub map_db_path: PathBuf,
}

#[derive(Debug, Default, Clone)]
pub struct StatusSnapshot {
    pub online: bool,
    pub syncing: bool,
    pub last_error: Option<String>,
    pub last_full_sync: Option<String>,
    pub library_items: u64,
    pub library_gen: u64,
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
    pub resync_notify: Notify,
    pub delta_notify: Notify,
    pub library_paths: RwLock<Option<LibraryPaths>>,
    pub in_flight_userdata: RwLock<HashMap<String, usize>>,
    pub userdata_epoch: AtomicU64,
    pub userdata_lock: tokio::sync::Mutex<()>,
    /// Serializes report-fetch-write for one item. Different items stay independent.
    stop_gates: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Epoch at which a local userdata update began, keyed by item id.
    userdata_begun: std::sync::Mutex<HashMap<String, u64>>,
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
            resync_notify: Notify::new(),
            delta_notify: Notify::new(),
            library_paths: RwLock::new(None),
            in_flight_userdata: RwLock::new(HashMap::new()),
            userdata_epoch: AtomicU64::new(0),
            userdata_lock: tokio::sync::Mutex::new(()),
            stop_gates: tokio::sync::Mutex::new(HashMap::new()),
            userdata_begun: std::sync::Mutex::new(HashMap::new()),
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
}
