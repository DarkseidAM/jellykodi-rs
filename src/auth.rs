use crate::config::Config;
use crate::error::{JellyError, Result};
use crate::jellyfin::types::AuthenticationResult;
use chrono::Utc;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock as StdRwLock;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};
use url::form_urlencoded;

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub client_name: String,
    pub device_name: String,
    pub device_id: String,
    pub client_version: String,
}

impl DeviceInfo {
    pub fn authorization_header_without_token(&self) -> String {
        let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        format!(
            "MediaBrowser Client=\"{}\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\"",
            enc(&self.client_name),
            enc(&self.device_name),
            enc(&self.device_id),
            enc(&self.client_version),
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TokenCache {
    token: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthStatus {
    pub state: &'static str,
    pub error: Option<String>,
    pub last_refresh: Option<String>,
    pub has_app_password: bool,
}

#[derive(Default)]
struct ReauthGate {
    failures: u32,
    next_attempt_at: Option<Instant>,
}

pub struct TokenStore {
    current: StdRwLock<String>,
    cache_path: Option<PathBuf>,
    username: Option<String>,
    app_password: Option<String>,
    user_id: String,
    initial_backoff: Duration,
    max_backoff: Duration,
    reauth_gate: AsyncMutex<ReauthGate>,
    status: StdRwLock<AuthStatus>,
}

impl TokenStore {
    pub fn new(cfg: &Config) -> Self {
        let username = cfg.username.clone().filter(|s| !s.is_empty());
        let app_password = cfg.app_password.clone().filter(|s| !s.is_empty());
        let has_app_password = username.is_some() && app_password.is_some();
        let initial_token = load_initial_token(
            cfg.token_cache_path.as_deref(),
            cfg.config_mtime,
            &cfg.access_token,
        );
        Self {
            current: StdRwLock::new(initial_token),
            cache_path: cfg.token_cache_path.clone(),
            username,
            app_password,
            user_id: cfg.user_id.clone(),
            initial_backoff: Duration::from_millis(cfg.reauth_initial_backoff_ms),
            max_backoff: Duration::from_millis(cfg.reauth_max_backoff_ms),
            reauth_gate: AsyncMutex::new(ReauthGate::default()),
            status: StdRwLock::new(AuthStatus {
                state: "ok",
                error: None,
                last_refresh: None,
                has_app_password,
            }),
        }
    }

    pub fn token(&self) -> String {
        self.current.read().unwrap().clone()
    }

    pub fn can_reauth(&self) -> bool {
        self.username.is_some() && self.app_password.is_some()
    }

    pub fn status(&self) -> AuthStatus {
        self.status.read().unwrap().clone()
    }

    pub async fn note_rejected_after_refresh(&self, status_code: u16) {
        let mut gate = self.reauth_gate.lock().await;
        gate.failures = gate.failures.saturating_add(1);
        let delay = backoff_delay(self.initial_backoff, self.max_backoff, gate.failures);
        gate.next_attempt_at = Some(Instant::now() + delay);
        let mut st = self.status.write().unwrap();
        st.state = "error";
        st.error = Some(format!(
            "refreshed token rejected ({status_code}); next retry in {}ms",
            delay.as_millis()
        ));
    }

    pub async fn reauthenticate(
        &self,
        failed_token: &str,
        http: &Client,
        base: &str,
        device: &DeviceInfo,
    ) -> Result<bool> {
        let (Some(username), Some(app_password)) = (&self.username, &self.app_password) else {
            return Err(JellyError::Unauthorized {
                status: 401,
                body: "no username/app_password configured for re-auth".into(),
            });
        };

        let mut gate = self.reauth_gate.lock().await;
        if self.token() != failed_token {
            return Ok(true);
        }
        if let Some(next) = gate.next_attempt_at
            && Instant::now() < next
        {
            return Err(JellyError::Unauthorized {
                status: 401,
                body: "re-auth backoff active".into(),
            });
        }

        {
            let mut st = self.status.write().unwrap();
            st.state = "reauthing";
        }

        let res = self
            .perform_login(http, base, device, username, app_password)
            .await;

        match res {
            Ok(new_token) => {
                *self.current.write().unwrap() = new_token.clone();
                if let Some(ref path) = self.cache_path
                    && let Err(e) = write_token_cache(path, &new_token)
                {
                    warn!("failed to write token cache {}: {e}", path.display());
                }
                gate.failures = 0;
                gate.next_attempt_at = None;
                {
                    let mut st = self.status.write().unwrap();
                    st.state = "ok";
                    st.error = None;
                    st.last_refresh = Some(Utc::now().to_rfc3339());
                }
                info!("token refreshed");
                Ok(true)
            }
            Err(e) => {
                gate.failures = gate.failures.saturating_add(1);
                let delay = backoff_delay(self.initial_backoff, self.max_backoff, gate.failures);
                gate.next_attempt_at = Some(Instant::now() + delay);
                let msg = sanitize_error(&e.to_string());
                {
                    let mut st = self.status.write().unwrap();
                    st.state = "error";
                    st.error = Some(msg);
                }
                warn!(
                    failures = gate.failures,
                    retry_ms = delay.as_millis() as u64,
                    "re-auth failed: {e}"
                );
                Err(e)
            }
        }
    }

    async fn perform_login(
        &self,
        http: &Client,
        base: &str,
        device: &DeviceInfo,
        username: &str,
        app_password: &str,
    ) -> Result<String> {
        let url = format!("{}/Users/AuthenticateByName", base.trim_end_matches('/'));
        let auth_hdr = HeaderValue::from_str(&device.authorization_header_without_token())
            .map_err(|e| JellyError::Other(format!("auth header: {e}")))?;
        let resp = http
            .post(&url)
            .header(AUTHORIZATION, auth_hdr)
            .json(&serde_json::json!({
                "Username": username,
                "Pw": app_password,
            }))
            .timeout(Duration::from_secs(15))
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let short = sanitize_error(&body);
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(JellyError::Unauthorized {
                    status: status.as_u16(),
                    body: short,
                });
            }
            return Err(JellyError::Api(format!("{status} {url}: {short}")));
        }

        let bytes = resp.bytes().await?;
        let parsed: AuthenticationResult = serde_json::from_slice(&bytes)?;
        if parsed.access_token.is_empty() {
            return Err(JellyError::Api("AuthenticateByName returned empty AccessToken".into()));
        }
        if normalize_user_id(&parsed.user.id) != normalize_user_id(&self.user_id) {
            return Err(JellyError::Config(format!(
                "authenticated user_id {} does not match configured user_id {}",
                parsed.user.id, self.user_id
            )));
        }
        Ok(parsed.access_token)
    }
}

fn normalize_user_id(id: &str) -> String {
    id.chars()
        .filter(|c| *c != '-' && *c != '{' && *c != '}')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn backoff_delay(initial: Duration, max: Duration, failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(30);
    let mult = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    initial.saturating_mul(mult).min(max)
}

fn sanitize_error(raw: &str) -> String {
    let trimmed = raw.trim();
    const MAX: usize = 200;
    if trimmed.len() <= MAX {
        trimmed.to_string()
    } else {
        let mut end = MAX;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &trimmed[..end])
    }
}

fn load_initial_token(
    cache_path: Option<&Path>,
    config_mtime: Option<SystemTime>,
    fallback: &str,
) -> String {
    if let Some(path) = cache_path
        && let Ok(meta) = std::fs::metadata(path)
        && let Ok(cache_mtime) = meta.modified()
        && config_mtime.is_none_or(|cfg_t| cache_mtime >= cfg_t)
        && let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(parsed) = serde_json::from_str::<TokenCache>(&raw)
        && !parsed.token.is_empty()
    {
        return parsed.token;
    }
    fallback.to_string()
}

fn write_token_cache(path: &Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("token_cache.json");
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", uuid::Uuid::new_v4()));
    let payload = serde_json::to_vec(&TokenCache {
        token: token.to_string(),
    })?;

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut fh = opts.open(&tmp)?;
    let write_res = (|| -> Result<()> {
        fh.write_all(&payload)?;
        fh.sync_all()?;
        Ok(())
    })();
    drop(fh);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn cache_write_is_atomic_and_mode_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token_cache.json");
        write_token_cache(&path, "secret-tok").unwrap();
        let loaded = load_initial_token(Some(&path), None, "fallback");
        assert_eq!(loaded, "secret-tok");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn cache_newer_than_config_wins_and_older_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token_cache.json");
        write_token_cache(&path, "cached-tok").unwrap();

        let past = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(
            load_initial_token(Some(&path), Some(past), "cfg-tok"),
            "cached-tok"
        );

        let future = SystemTime::now() + Duration::from_secs(3600);
        assert_eq!(
            load_initial_token(Some(&path), Some(future), "cfg-tok"),
            "cfg-tok"
        );
    }

    #[tokio::test]
    async fn single_flight_returns_ok_when_token_already_swapped() {
        let cfg = Config {
            user_id: "u1".into(),
            access_token: "fresh-tok".into(),
            username: Some("alice".into()),
            app_password: Some("pw".into()),
            ..Config::default()
        };
        let store = TokenStore::new(&cfg);
        let http = Client::new();
        let dev = DeviceInfo {
            client_name: "jellykodi-rs".into(),
            device_name: "CoreELEC".into(),
            device_id: "d1".into(),
            client_version: "0.7.4".into(),
        };
        // Caller passes stale token; store already has "fresh-tok" -> returns Ok(true) without network.
        let swapped = store
            .reauthenticate("stale-tok", &http, "http://127.0.0.1:1", &dev)
            .await
            .unwrap();
        assert!(swapped);
    }

    #[test]
    fn backoff_math_doubles_and_caps() {
        let init = Duration::from_millis(200);
        let max = Duration::from_millis(1000);
        assert_eq!(backoff_delay(init, max, 1), Duration::from_millis(200));
        assert_eq!(backoff_delay(init, max, 2), Duration::from_millis(400));
        assert_eq!(backoff_delay(init, max, 3), Duration::from_millis(800));
        assert_eq!(backoff_delay(init, max, 4), Duration::from_millis(1000));
        assert_eq!(backoff_delay(init, max, 20), Duration::from_millis(1000));
    }

    #[test]
    fn normalize_user_id_ignores_dashes_braces_and_case() {
        assert_eq!(
            normalize_user_id("{A1B2C3D4-E5F6-1111-2222-333344445555}"),
            normalize_user_id("a1b2c3d4e5f611112222333344445555")
        );
    }
}
