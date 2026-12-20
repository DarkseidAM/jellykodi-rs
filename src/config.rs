use crate::error::{JellyError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_WS_RECONNECT_MS: u64 = 3_600_000;
const MAX_KODISYNC_PUBLISH_DELAY_SECS: i64 = 3_600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub server_url: String,
    pub user_id: String,
    pub access_token: String,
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
    /// KodiSyncQueue publish delay subtracted from delta checkpoints.
    #[serde(default = "default_kodisync_publish_delay_secs")]
    pub kodisync_publish_delay_secs: i64,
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

fn default_kodisync_publish_delay_secs() -> i64 {
    5
}

impl Default for Config {
    fn default() -> Self {
        let addon_data = PathBuf::from("/storage/.kodi/userdata/addon_data/plugin.video.jellykodi");
        Self {
            server_url: "https://jellyfin.darkseid.in".into(),
            user_id: String::new(),
            access_token: String::new(),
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
            kodisync_publish_delay_secs: default_kodisync_publish_delay_secs(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| JellyError::Config(format!("read {}: {e}", path.display())))?;
        let mut cfg: Config = serde_json::from_str(&raw)
            .map_err(|e| JellyError::Config(format!("parse {}: {e}", path.display())))?;
        cfg.server_url = cfg.server_url.trim_end_matches('/').to_string();
        if cfg.access_token.is_empty() || cfg.user_id.is_empty() {
            return Err(JellyError::Config(
                "user_id and access_token are required".into(),
            ));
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
        Ok(cfg)
    }

    pub fn base_url(&self) -> &str {
        &self.server_url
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
}
