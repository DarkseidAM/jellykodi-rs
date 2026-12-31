use crate::error::{JellyError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_WS_RECONNECT_MS: u64 = 3_600_000;
const MAX_REAUTH_BACKOFF_MS: u64 = 3_600_000;
const MAX_KODISYNC_PUBLISH_DELAY_SECS: i64 = 3_600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub server_url: String,
    #[serde(default)]
    pub server_id: Option<String>,
    pub user_id: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub app_password: Option<String>,
    #[serde(default)]
    pub token_cache_path: Option<PathBuf>,
    pub device_id: String,
    pub device_name: String,
    /// Unix socket for IPC with the Kodi Python shim.
    pub socket_path: PathBuf,
    /// Kodi Database directory (contains MyVideos*.db).
    pub kodi_db_dir: PathBuf,
    /// Temp dir for staging MyVideos builds.
    pub staging_dir: PathBuf,
    /// Path to jellykodi_map.db (jellyfin_id ↔ kodi ids).
    pub map_db_path: PathBuf,
    pub playback_timeout_secs: u64,
    pub http_timeout_secs: u64,
    pub sync_page_size: u32,
    pub sync_concurrency: usize,
    pub sync_concurrency_playing: usize,
    pub cast_limit: usize,
    pub kodisync_poll_secs: u64,
    /// Timeout for the interactive widget refresh (REFRESH_WIDGETS).
    #[serde(default = "default_widget_now_timeout_secs")]
    pub widget_now_timeout_secs: u64,
    /// Timeout for the startup widget prime (PRIME_WIDGETS).
    #[serde(default = "default_widget_prime_timeout_secs")]
    pub widget_prime_timeout_secs: u64,
    /// Initial WebSocket reconnect backoff.
    #[serde(default = "default_ws_reconnect_initial_ms")]
    pub ws_reconnect_initial_ms: u64,
    /// Maximum WebSocket reconnect backoff.
    #[serde(default = "default_ws_reconnect_max_ms")]
    pub ws_reconnect_max_ms: u64,
    /// Initial failed re-auth retry delay.
    #[serde(default = "default_reauth_initial_backoff_ms")]
    pub reauth_initial_backoff_ms: u64,
    /// Maximum re-auth retry delay.
    #[serde(default = "default_reauth_max_backoff_ms")]
    pub reauth_max_backoff_ms: u64,
    /// KodiSyncQueue publish delay subtracted from delta checkpoints.
    #[serde(default = "default_kodisync_publish_delay_secs")]
    pub kodisync_publish_delay_secs: i64,
    /// Allow other UIDs to connect to the IPC Unix socket (mode 0666 instead of 0600).
    #[serde(default)]
    pub ipc_allow_other_uid: bool,
    /// Set by the setup wizard in the same atomic config write as a confirmed
    /// account/library switch; the next daemon start rebuilds the library and
    /// clears it once the replacement is installed.
    #[serde(default)]
    pub pending_library_rebuild: bool,
    /// Unique generation for the pending rebuild request; an older daemon only
    /// acknowledges the generation it loaded.
    #[serde(default)]
    pub pending_library_rebuild_generation: Option<String>,
    #[serde(skip)]
    pub config_mtime: Option<std::time::SystemTime>,
    #[serde(skip)]
    pub config_path: Option<PathBuf>,
}

fn default_widget_now_timeout_secs() -> u64 {
    25
}

fn default_widget_prime_timeout_secs() -> u64 {
    80
}

fn default_ws_reconnect_initial_ms() -> u64 {
    1000
}

fn default_ws_reconnect_max_ms() -> u64 {
    60_000
}

fn default_reauth_initial_backoff_ms() -> u64 {
    2000
}

fn default_reauth_max_backoff_ms() -> u64 {
    300_000
}

fn default_kodisync_publish_delay_secs() -> i64 {
    5
}

impl Default for Config {
    fn default() -> Self {
        let addon_data = PathBuf::from("/storage/.kodi/userdata/addon_data/plugin.video.jellykodi");
        Self {
            server_url: "https://jellyfin.example.com".into(),
            server_id: None,
            user_id: String::new(),
            access_token: String::new(),
            username: None,
            app_password: None,
            token_cache_path: None,
            device_id: uuid::Uuid::new_v4().to_string(),
            device_name: "CoreELEC".into(),
            socket_path: addon_data.join("jellykodi.sock"),
            kodi_db_dir: PathBuf::from("/storage/.kodi/userdata/Database"),
            staging_dir: PathBuf::from("/storage/.kodi/temp"),
            map_db_path: addon_data.join("jellykodi_map.db"),
            playback_timeout_secs: 20,
            http_timeout_secs: 60,
            sync_page_size: 300,
            sync_concurrency: 4,
            sync_concurrency_playing: 1,
            cast_limit: 15,
            kodisync_poll_secs: 300,
            widget_now_timeout_secs: default_widget_now_timeout_secs(),
            widget_prime_timeout_secs: default_widget_prime_timeout_secs(),
            ws_reconnect_initial_ms: default_ws_reconnect_initial_ms(),
            ws_reconnect_max_ms: default_ws_reconnect_max_ms(),
            reauth_initial_backoff_ms: default_reauth_initial_backoff_ms(),
            reauth_max_backoff_ms: default_reauth_max_backoff_ms(),
            kodisync_publish_delay_secs: default_kodisync_publish_delay_secs(),
            ipc_allow_other_uid: false,
            pending_library_rebuild: false,
            pending_library_rebuild_generation: None,
            config_mtime: None,
            config_path: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| JellyError::Config(format!("read {}: {e}", path.display())))?;
        let mut cfg: Config = serde_json::from_str(&raw)
            .map_err(|e| JellyError::Config(format!("parse {}: {e}", path.display())))?;
        cfg.config_mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        cfg.config_path = Some(path.to_path_buf());
        let trimmed_url = cfg.server_url.trim();
        if trimmed_url.chars().any(char::is_whitespace) {
            return Err(JellyError::Config(
                "server_url must not contain whitespace".into(),
            ));
        }
        cfg.server_url = trimmed_url.trim_end_matches('/').to_string();
        let parsed_url = url::Url::parse(&cfg.server_url)
            .map_err(|e| JellyError::Config(format!("invalid server_url: {e}")))?;
        if !matches!(parsed_url.scheme(), "http" | "https")
            || !parsed_url.host_str().is_some_and(|h| !h.is_empty())
        {
            return Err(JellyError::Config(
                "server_url must use http or https scheme with a non-empty host".into(),
            ));
        }
        if cfg.token_cache_path.as_ref().is_none_or(|p| p.as_os_str().is_empty()) {
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            cfg.token_cache_path = Some(dir.join("token_cache.json"));
        }
        if cfg.user_id.is_empty() {
            return Err(JellyError::Config("user_id is required".into()));
        }
        let has_user = cfg.username.as_deref().is_some_and(|s| !s.is_empty());
        let has_pass = cfg.app_password.as_deref().is_some_and(|s| !s.is_empty());
        if has_user != has_pass {
            return Err(JellyError::Config(
                "username and app_password must be set together".into(),
            ));
        }
        if cfg.access_token.is_empty() && !(has_user && has_pass) {
            return Err(JellyError::Config(
                "access_token or (username and app_password) is required".into(),
            ));
        }
        for (field, is_zero) in [
            ("sync_page_size", cfg.sync_page_size == 0),
            ("sync_concurrency", cfg.sync_concurrency == 0),
            ("http_timeout_secs", cfg.http_timeout_secs == 0),
            ("playback_timeout_secs", cfg.playback_timeout_secs == 0),
            ("widget_now_timeout_secs", cfg.widget_now_timeout_secs == 0),
            ("widget_prime_timeout_secs", cfg.widget_prime_timeout_secs == 0),
        ] {
            if is_zero {
                return Err(JellyError::Config(format!("{field} must be > 0")));
            }
        }
        if cfg.kodisync_publish_delay_secs < 0
            || cfg.kodisync_publish_delay_secs > MAX_KODISYNC_PUBLISH_DELAY_SECS
        {
            return Err(JellyError::Config(format!(
                "kodisync_publish_delay_secs must be between 0 and {MAX_KODISYNC_PUBLISH_DELAY_SECS}"
            )));
        }
        if cfg.ws_reconnect_initial_ms == 0 || cfg.ws_reconnect_max_ms == 0 {
            return Err(JellyError::Config(
                "ws_reconnect_initial_ms and ws_reconnect_max_ms must be > 0".into(),
            ));
        }
        if cfg.ws_reconnect_initial_ms > MAX_WS_RECONNECT_MS
            || cfg.ws_reconnect_max_ms > MAX_WS_RECONNECT_MS
        {
            return Err(JellyError::Config(format!(
                "ws_reconnect_initial_ms and ws_reconnect_max_ms must be <= {MAX_WS_RECONNECT_MS}"
            )));
        }
        if cfg.reauth_initial_backoff_ms == 0
            || cfg.reauth_max_backoff_ms == 0
            || cfg.reauth_initial_backoff_ms > cfg.reauth_max_backoff_ms
            || cfg.reauth_max_backoff_ms > MAX_REAUTH_BACKOFF_MS
        {
            return Err(JellyError::Config(format!(
                "reauth_initial_backoff_ms and reauth_max_backoff_ms must satisfy 1 <= initial <= max <= {MAX_REAUTH_BACKOFF_MS}"
            )));
        }
        Ok(cfg)
    }

    pub fn base_url(&self) -> &str {
        &self.server_url
    }

    /// Remove `pending_library_rebuild` from the on-disk config after a successful
    /// rebuild, preserving every other setting and the file permissions. Only the
    /// generation loaded by this daemon is acknowledged, and the read-rewrite runs
    /// under the shared config lock used by the Python wizard.
    pub fn clear_pending_library_rebuild(&self) -> Result<()> {
        let Some(path) = self.config_path.as_deref() else {
            return Ok(());
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lock.lock()?;
        let result = self.clear_pending_library_rebuild_locked(path, parent);
        let _ = lock.unlock();
        result
    }

    fn clear_pending_library_rebuild_locked(&self, path: &Path, parent: &Path) -> Result<()> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let original_metadata = std::fs::metadata(path).ok();
        let original_modified = original_metadata
            .as_ref()
            .and_then(|m| m.modified().ok());
        let mut value: serde_json::Value = serde_json::from_str(&raw)?;
        let Some(obj) = value.as_object_mut() else {
            return Ok(());
        };
        let disk_pending = obj
            .get("pending_library_rebuild")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let disk_generation = obj
            .get("pending_library_rebuild_generation")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let matches_loaded_generation = match self.pending_library_rebuild_generation.as_deref() {
            Some(expected) => disk_pending && disk_generation.as_deref() == Some(expected),
            None => {
                self.pending_library_rebuild && disk_pending && disk_generation.is_none()
            }
        };
        if !matches_loaded_generation {
            return Ok(());
        }
        obj.remove("pending_library_rebuild");
        obj.remove("pending_library_rebuild_generation");
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.json");
        let tmp = parent.join(format!(
            ".{file_name}.tmp.{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data = serde_json::to_vec_pretty(&value)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = (|| -> Result<()> {
            let mut file = options.open(&tmp)?;
            std::io::Write::write_all(&mut file, &data)?;
            file.sync_all()?;
            // Keep the original config mtime so a refreshed token_cache written
            // after the config was loaded remains "fresh" on the next restart.
            // Set it while the temp file is still writable, before read-only
            // permissions are applied and it is renamed into place.
            if let Some(modified) = original_modified {
                let _ = file.set_times(std::fs::FileTimes::new().set_modified(modified));
            }
            drop(file);
            if let Some(meta) = original_metadata.as_ref() {
                let _ = std::fs::set_permissions(&tmp, meta.permissions());
            }
            std::fs::rename(&tmp, path)?;
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        write_result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_strips_trailing_slash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            user_id: "user".into(),
            access_token: "token".into(),
            server_url: "https://example.test/".into(),
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.user_id, "user");
        assert_eq!(loaded.access_token, "token");
        assert_eq!(loaded.server_url, "https://example.test");
    }

    #[test]
    fn legacy_config_without_new_fields_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // Exactly the 15 fields a deployed device config.json has today.
        let legacy = serde_json::json!({
            "server_url": "https://example.test",
            "user_id": "u",
            "access_token": "t",
            "device_id": "d",
            "device_name": "CoreELEC",
            "socket_path": "/tmp/s.sock",
            "kodi_db_dir": "/tmp/db",
            "staging_dir": "/tmp/staging",
            "map_db_path": "/tmp/map.db",
            "playback_timeout_secs": 20,
            "http_timeout_secs": 60,
            "sync_page_size": 300,
            "sync_concurrency": 4,
            "sync_concurrency_playing": 1,
            "cast_limit": 15,
            "kodisync_poll_secs": 300
        });
        std::fs::write(&path, legacy.to_string()).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.widget_now_timeout_secs, 25);
        assert_eq!(cfg.widget_prime_timeout_secs, 80);
        assert_eq!(cfg.ws_reconnect_initial_ms, 1000);
        assert_eq!(cfg.ws_reconnect_max_ms, 60_000);
        assert_eq!(cfg.kodisync_publish_delay_secs, 5);
    }

    #[test]
    fn negative_publish_delay_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            user_id: "user".into(),
            access_token: "token".into(),
            kodisync_publish_delay_secs: -1,
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(err.to_string().contains("kodisync_publish_delay_secs"));
    }

    #[test]
    fn zero_publish_delay_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            user_id: "user".into(),
            access_token: "token".into(),
            kodisync_publish_delay_secs: 0,
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(Config::load(&path).unwrap().kodisync_publish_delay_secs, 0);
    }

    #[test]
    fn zero_reconnect_delays_are_rejected() {
        for (initial, max) in [(0u64, 1_000u64), (1_000u64, 0u64)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let cfg = Config {
                user_id: "user".into(),
                access_token: "token".into(),
                ws_reconnect_initial_ms: initial,
                ws_reconnect_max_ms: max,
                ..Config::default()
            };
            std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let err = Config::load(&path).unwrap_err();
            assert!(err.to_string().contains("ws_reconnect"));
        }
    }

    #[test]
    fn reconnect_and_publish_delay_bounds_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config {
            user_id: "user".into(),
            access_token: "token".into(),
            ..Config::default()
        };
        let accepted = Config {
            ws_reconnect_initial_ms: MAX_WS_RECONNECT_MS,
            ws_reconnect_max_ms: MAX_WS_RECONNECT_MS,
            kodisync_publish_delay_secs: MAX_KODISYNC_PUBLISH_DELAY_SECS,
            ..base.clone()
        };
        std::fs::write(&path, serde_json::to_string_pretty(&accepted).unwrap()).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.ws_reconnect_initial_ms, MAX_WS_RECONNECT_MS);
        assert_eq!(loaded.ws_reconnect_max_ms, MAX_WS_RECONNECT_MS);
        assert_eq!(
            loaded.kodisync_publish_delay_secs,
            MAX_KODISYNC_PUBLISH_DELAY_SECS
        );

        for (initial, max, delay) in [
            (MAX_WS_RECONNECT_MS + 1, MAX_WS_RECONNECT_MS, 5),
            (MAX_WS_RECONNECT_MS, MAX_WS_RECONNECT_MS + 1, 5),
            (1_000, 60_000, MAX_KODISYNC_PUBLISH_DELAY_SECS + 1),
        ] {
            let rejected = Config {
                ws_reconnect_initial_ms: initial,
                ws_reconnect_max_ms: max,
                kodisync_publish_delay_secs: delay,
                ..base.clone()
            };
            std::fs::write(&path, serde_json::to_string_pretty(&rejected).unwrap()).unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            if delay > MAX_KODISYNC_PUBLISH_DELAY_SECS {
                assert!(err.contains("kodisync_publish_delay_secs"), "{err}");
            } else {
                assert!(err.contains("ws_reconnect"), "{err}");
            }
        }
    }

    #[test]
    fn config_missing_a_required_field_still_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"server_url":"https://x","user_id":"u","access_token":"t"}"#).unwrap();
        assert!(Config::load(&path).is_err());
    }

    #[test]
    fn auth_fields_parse_and_derive_token_cache_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            user_id: "user".into(),
            username: Some("alice".into()),
            app_password: Some("app-pw".into()),
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.username.as_deref(), Some("alice"));
        assert_eq!(loaded.app_password.as_deref(), Some("app-pw"));
        assert_eq!(loaded.token_cache_path, Some(dir.path().join("token_cache.json")));
        assert_eq!(loaded.reauth_initial_backoff_ms, 2000);
        assert_eq!(loaded.reauth_max_backoff_ms, 300_000);
        assert!(loaded.config_mtime.is_some());
    }

    #[test]
    fn missing_both_token_and_credentials_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            user_id: "user".into(),
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        let err = Config::load(&path).unwrap_err().to_string();
        assert!(err.contains("access_token"), "{err}");
    }

    #[test]
    fn partial_credentials_are_rejected() {
        for (u, p) in [(Some("alice"), None), (None, Some("pw")), (Some("alice"), Some(""))] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let cfg = Config {
                user_id: "user".into(),
                access_token: "tok".into(),
                username: u.map(str::to_string),
                app_password: p.map(str::to_string),
                ..Config::default()
            };
            std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            assert!(err.contains("username and app_password"), "{err}");
        }
    }

    #[test]
    fn reauth_backoff_bounds_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config {
            user_id: "user".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        for (initial, max) in [
            (0, 1000),
            (1000, 0),
            (5000, 1000),
            (1000, MAX_REAUTH_BACKOFF_MS + 1),
        ] {
            let cfg = Config {
                reauth_initial_backoff_ms: initial,
                reauth_max_backoff_ms: max,
                ..base.clone()
            };
            std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            assert!(err.contains("reauth_"), "{err}");
        }
    }

    #[test]
    fn load_trims_ends_and_rejects_internal_whitespace_in_server_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let make = |url: &str| Config {
            user_id: "user".into(),
            access_token: "token".into(),
            server_url: url.into(),
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_string_pretty(&make("  https://example.test/  ")).unwrap())
            .unwrap();
        assert_eq!(Config::load(&path).unwrap().server_url, "https://example.test");

        std::fs::write(&path, serde_json::to_string_pretty(&make("https://example.test/a b")).unwrap())
            .unwrap();
        let err = Config::load(&path).unwrap_err().to_string();
        assert!(err.contains("whitespace"), "{err}");
    }

    #[test]
    fn invalid_server_url_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for bad in ["", "ftp://example.test", "not-a-url", "https://"] {
            let cfg = Config {
                user_id: "user".into(),
                access_token: "token".into(),
                server_url: bad.into(),
                ..Config::default()
            };
            std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            assert!(err.contains("server_url"), "expected server_url error for {bad:?}, got: {err}");
        }
    }

    #[test]
    fn pending_library_rebuild_round_trips_and_clears_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            server_url: "https://example.test".into(),
            user_id: "user".into(),
            access_token: "token".into(),
            pending_library_rebuild: true,
            ..Config::default()
        };
        let mut value = serde_json::to_value(&cfg).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("custom_knob".into(), serde_json::json!(7));
        std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        let old_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(old_mtime))
            .unwrap();
        drop(file);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        let loaded = Config::load(&path).unwrap();
        assert!(loaded.pending_library_rebuild);
        loaded.clear_pending_library_rebuild().unwrap();
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(stored.get("pending_library_rebuild").is_none());
        assert!(stored.get("pending_library_rebuild_generation").is_none());
        assert_eq!(stored["custom_knob"], 7);
        assert_eq!(stored["user_id"], "user");
        assert!(!Config::load(&path).unwrap().pending_library_rebuild);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old_mtime);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.contains(".tmp."))
            })
            .collect();
        assert!(leftovers.is_empty(), "config temp file left behind");
    }

    #[test]
    fn clear_pending_rebuild_ignores_a_newer_setup_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let make_cfg = |generation: &str| Config {
            server_url: "https://example.test".into(),
            user_id: "user".into(),
            access_token: "token".into(),
            pending_library_rebuild: true,
            pending_library_rebuild_generation: Some(generation.into()),
            ..Config::default()
        };
        let value = serde_json::to_value(make_cfg("new-generation")).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

        let current = Config::load(&path).unwrap();
        assert_eq!(
            current.pending_library_rebuild_generation.as_deref(),
            Some("new-generation")
        );
        current.clear_pending_library_rebuild().unwrap();
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(stored.get("pending_library_rebuild").is_none());
        assert!(stored.get("pending_library_rebuild_generation").is_none());

        // Simulate an older daemon loaded with an earlier generation; a newer
        // setup save must survive its acknowledgement.
        std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        let mut stale_daemon = make_cfg("old-generation");
        stale_daemon.config_path = Some(path.clone());
        stale_daemon.clear_pending_library_rebuild().unwrap();
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["pending_library_rebuild"], true);
        assert_eq!(stored["pending_library_rebuild_generation"], "new-generation");
    }

    #[test]
    fn clear_pending_rebuild_ignores_generationless_newer_request_when_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let disk = Config {
            server_url: "https://example.test".into(),
            user_id: "user".into(),
            access_token: "token".into(),
            pending_library_rebuild: true,
            ..Config::default()
        };
        std::fs::write(&path, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();
        let stale_daemon = Config {
            server_url: "https://example.test".into(),
            user_id: "user".into(),
            access_token: "token".into(),
            pending_library_rebuild: false,
            config_path: Some(path.clone()),
            ..Config::default()
        };
        stale_daemon.clear_pending_library_rebuild().unwrap();
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["pending_library_rebuild"], true);
    }

    #[test]
    fn zero_positive_bounds_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config {
            user_id: "user".into(),
            access_token: "token".into(),
            ..Config::default()
        };
        let cases: Vec<(&str, Config)> = vec![
            ("sync_page_size", Config { sync_page_size: 0, ..base.clone() }),
            ("sync_concurrency", Config { sync_concurrency: 0, ..base.clone() }),
            ("http_timeout_secs", Config { http_timeout_secs: 0, ..base.clone() }),
            ("playback_timeout_secs", Config { playback_timeout_secs: 0, ..base.clone() }),
            ("widget_now_timeout_secs", Config { widget_now_timeout_secs: 0, ..base.clone() }),
            ("widget_prime_timeout_secs", Config { widget_prime_timeout_secs: 0, ..base.clone() }),
        ];
        for (field, cfg) in cases {
            std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            assert!(err.contains(field), "expected {field} error, got: {err}");
        }
    }
}
