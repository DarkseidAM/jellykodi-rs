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
    #[serde(default)]
    server_url: String,
    #[serde(default)]
    server_id: Option<String>,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    device_id: String,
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

struct ReauthStatusGuard<'a> {
    status: &'a StdRwLock<AuthStatus>,
    prev_state: &'static str,
    settled: bool,
}

impl Drop for ReauthStatusGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let mut st = self.status.write().unwrap();
            st.state = self.prev_state;
        }
    }
}

pub struct TokenStore {
    current: StdRwLock<String>,
    cache_path: Option<PathBuf>,
    username: Option<String>,
    app_password: Option<String>,
    server_url: String,
    server_id: Option<String>,
    user_id: String,
    device_id: String,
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
            &cfg.server_url,
            cfg.server_id.as_deref(),
            &cfg.user_id,
            &cfg.device_id,
            &cfg.access_token,
        );
        Self {
            current: StdRwLock::new(initial_token),
            cache_path: cfg.token_cache_path.clone(),
            username,
            app_password,
            server_url: cfg.server_url.clone(),
            server_id: cfg.server_id.clone(),
            user_id: cfg.user_id.clone(),
            device_id: cfg.device_id.clone(),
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

    pub async fn note_rejected_after_refresh(&self, rejected_token: &str, status_code: u16) {
        let mut gate = self.reauth_gate.lock().await;
        if self.token() != rejected_token {
            return;
        }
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

        let prev_state = {
            let mut st = self.status.write().unwrap();
            let prev = st.state;
            st.state = "reauthing";
            prev
        };
        let mut status_guard = ReauthStatusGuard {
            status: &self.status,
            prev_state,
            settled: false,
        };

        let res = self
            .perform_login(http, base, device, username, app_password)
            .await;

        match res {
            Ok(new_token) => {
                *self.current.write().unwrap() = new_token.clone();
                if let Some(ref path) = self.cache_path
                    && let Err(e) = write_token_cache(
                        path,
                        &new_token,
                        &self.server_url,
                        self.server_id.as_deref(),
                        &self.user_id,
                        &self.device_id,
                    )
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
                status_guard.settled = true;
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
                status_guard.settled = true;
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
        validate_credential_transport(base)?;
        let parsed = authenticate_by_name(http, base, device, username, app_password).await?;
        if normalize_user_id(&parsed.user.id) != normalize_user_id(&self.user_id) {
            return Err(JellyError::Config(format!(
                "authenticated user_id {} does not match configured user_id {}",
                parsed.user.id, self.user_id
            )));
        }
        Ok(parsed.access_token)
    }
}

pub(crate) async fn authenticate_by_name(
    http: &Client,
    base: &str,
    device: &DeviceInfo,
    username: &str,
    app_password: &str,
) -> Result<AuthenticationResult> {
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
    Ok(parsed)
}

pub(crate) fn normalize_user_id(id: &str) -> String {
    id.chars()
        .filter(|c| *c != '-' && *c != '{' && *c != '}')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub(crate) fn validate_credential_transport(base: &str) -> Result<()> {
    let parsed = url::Url::parse(base)
        .map_err(|e| JellyError::Config(format!("invalid server_url {base}: {e}")))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1" | "[::1]")) => {
            Ok(())
        }
        other => Err(JellyError::Config(format!(
            "refusing to send app_password over unencrypted {other}:// transport"
        ))),
    }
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
    server_url: &str,
    server_id: Option<&str>,
    user_id: &str,
    device_id: &str,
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
        let configured_server_id = server_id.filter(|s| !s.is_empty());
        let cached_server_id = parsed.server_id.as_deref().filter(|s| !s.is_empty());
        let server_id_mismatch = matches!(
            (configured_server_id, cached_server_id),
            (Some(a), Some(b)) if a != b
        );
        let server_id_match = matches!(
            (configured_server_id, cached_server_id),
            (Some(a), Some(b)) if a == b
        );
        let identity_ok =
            !server_id_mismatch && (server_id_match || parsed.server_url == server_url);
        if identity_ok
            && normalize_user_id(&parsed.user_id) == normalize_user_id(user_id)
            && parsed.device_id == device_id
        {
            return parsed.token;
        }
    }
    fallback.to_string()
}

fn write_token_cache(
    path: &Path,
    token: &str,
    server_url: &str,
    server_id: Option<&str>,
    user_id: &str,
    device_id: &str,
) -> Result<()> {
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
        server_url: server_url.to_string(),
        server_id: server_id.map(str::to_string),
        user_id: normalize_user_id(user_id),
        device_id: device_id.to_string(),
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
        write_token_cache(&path, "secret-tok", "https://jf.test", None, "u1", "d1").unwrap();
        let loaded = load_initial_token(
            Some(&path),
            None,
            "https://jf.test",
            None,
            "u1",
            "d1",
            "fallback",
        );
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
        write_token_cache(&path, "cached-tok", "https://jf.test", None, "u1", "d1").unwrap();

        let past = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(
            load_initial_token(
                Some(&path),
                Some(past),
                "https://jf.test",
                None,
                "u1",
                "d1",
                "cfg-tok"
            ),
            "cached-tok"
        );

        let future = SystemTime::now() + Duration::from_secs(3600);
        assert_eq!(
            load_initial_token(
                Some(&path),
                Some(future),
                "https://jf.test",
                None,
                "u1",
                "d1",
                "cfg-tok"
            ),
            "cfg-tok"
        );
    }

    #[test]
    fn cache_ignores_token_from_mismatched_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token_cache.json");
        write_token_cache(&path, "account-a-tok", "https://jf.test", None, "user-a", "dev-1").unwrap();

        assert_eq!(
            load_initial_token(
                Some(&path),
                None,
                "https://jf.test",
                None,
                "user-b",
                "dev-1",
                "cfg-tok"
            ),
            "cfg-tok"
        );
        assert_eq!(
            load_initial_token(
                Some(&path),
                None,
                "https://other.test",
                None,
                "user-a",
                "dev-1",
                "cfg-tok"
            ),
            "cfg-tok"
        );
        assert_eq!(
            load_initial_token(
                Some(&path),
                None,
                "https://jf.test",
                None,
                "user-a",
                "dev-2",
                "cfg-tok"
            ),
            "cfg-tok"
        );
    }

    #[test]
    fn cache_accepts_matching_server_id_after_url_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token_cache.json");
        write_token_cache(
            &path,
            "same-server-tok",
            "http://192.168.1.10:8096",
            Some("srv-1"),
            "u1",
            "d1",
        )
        .unwrap();
        assert_eq!(
            load_initial_token(
                Some(&path),
                None,
                "http://192.168.1.20:8096",
                Some("srv-1"),
                "u1",
                "d1",
                "cfg-tok"
            ),
            "same-server-tok"
        );
        assert_eq!(
            load_initial_token(
                Some(&path),
                None,
                "http://192.168.1.20:8096",
                Some("srv-2"),
                "u1",
                "d1",
                "cfg-tok"
            ),
            "cfg-tok"
        );
    }

    #[test]
    fn validate_credential_transport_allows_https_and_loopback_only() {
        assert!(validate_credential_transport("https://jellyfin.example.com").is_ok());
        assert!(validate_credential_transport("http://127.0.0.1:8096").is_ok());
        assert!(validate_credential_transport("http://localhost:8096").is_ok());
        assert!(validate_credential_transport("http://[::1]:8096").is_ok());
        assert!(validate_credential_transport("http://jellyfin.example.com").is_err());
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

    #[tokio::test]
    async fn stale_rejected_token_does_not_overwrite_newer_token_status() {
        let cfg = Config {
            user_id: "u1".into(),
            access_token: "newer-tok".into(),
            username: Some("alice".into()),
            app_password: Some("pw".into()),
            ..Config::default()
        };
        let store = TokenStore::new(&cfg);
        store.note_rejected_after_refresh("older-tok", 401).await;
        let st = store.status();
        assert_eq!(st.state, "ok");
        assert!(st.error.is_none());
    }

    #[test]
    fn status_guard_restores_previous_state_on_drop() {
        let status = StdRwLock::new(AuthStatus {
            state: "ok",
            error: None,
            last_refresh: None,
            has_app_password: true,
        });
        {
            let prev = status.read().unwrap().state;
            status.write().unwrap().state = "reauthing";
            let _guard = ReauthStatusGuard {
                status: &status,
                prev_state: prev,
                settled: false,
            };
        }
        assert_eq!(status.read().unwrap().state, "ok");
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
