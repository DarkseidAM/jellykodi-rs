//! Jellyfin **12.x** HTTP client.
//!
//! Auth follows the Jellyfin 12 scheme only:
//! `Authorization: MediaBrowser Client="…", Device="…", DeviceId="…", Version="…", Token="…"`
//! Legacy `X-Emby-Token` / `api_key` / `/emby` prefixes are intentionally unsupported.

pub mod types;
pub mod ws;

use crate::auth::{AuthStatus, DeviceInfo, TokenStore, normalize_user_id};
use crate::config::Config;
use crate::error::{JellyError, Result};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;
use types::*;
use url::form_urlencoded;

pub const CLIENT_NAME: &str = "jellykodi-rs";
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Walks episodes in order. Same-slot copies are skipped only when both indexes are known.
#[derive(Default)]
pub struct AdjacentScan {
    seen: bool,
    season: Option<i32>,
    episode: Option<i32>,
}

impl AdjacentScan {
    pub fn observe(&mut self, item: JellyfinItem, item_id: &str) -> Option<JellyfinItem> {
        if self.seen {
            let same_slot = self.season.is_some()
                && self.episode.is_some()
                && item.parent_index == self.season
                && item.index_number == self.episode;
            if same_slot {
                return None;
            }
            return Some(item);
        }
        if item.id == item_id {
            self.seen = true;
            self.season = item.parent_index;
            self.episode = item.index_number;
        }
        None
    }
}

fn scan_adjacent_next(items: Vec<JellyfinItem>, item_id: &str) -> (bool, Option<JellyfinItem>) {
    let mut scan = AdjacentScan::default();
    for item in items {
        if let Some(next) = scan.observe(item, item_id) {
            return (true, Some(next));
        }
    }
    (scan.seen, None)
}

/// Skip later copies of the current season/episode only when both indexes are known.
#[cfg(test)]
pub fn pick_adjacent_next(items: Vec<JellyfinItem>, item_id: &str) -> Option<JellyfinItem> {
    scan_adjacent_next(items, item_id).1
}

/// Collect alternate merged version IDs for an item, excluding `item_id` itself.
pub fn sibling_version_ids(
    item_id: &str,
    item: Option<&JellyfinItem>,
    media_sources: &[types::MediaSource],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |id: &str| {
        if !id.is_empty() && id != item_id && !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    };
    if let Some(it) = item {
        if let Some(pid) = it.primary_version_id.as_deref() {
            push(pid);
        }
        if let Some(sources) = it.media_sources.as_deref() {
            for src in sources {
                push(&src.id);
            }
        }
    }
    for src in media_sources {
        push(&src.id);
    }
    out
}

#[derive(Clone)]
pub struct JellyfinClient {
    http: Client,
    auth_http: Client,
    base: String,
    configured_server_id: Option<String>,
    resolved_server_id: Arc<std::sync::Mutex<Option<String>>>,
    account_key_aliases: Arc<std::sync::Mutex<Vec<String>>>,
    user_id: String,
    auth: Arc<TokenStore>,
    device_id: String,
    device_name: String,
    playback_timeout: Duration,
}

pub(crate) fn is_two_factor_challenge(body: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) => v.get("twoFactorRequired").and_then(|b| b.as_bool()) == Some(true),
        Err(_) => body.contains("twoFactorRequired"),
    }
}

fn map_status(status: reqwest::StatusCode, url: &str, body: String) -> JellyError {
    let code = status.as_u16();
    if code == 401 || (code == 403 && is_two_factor_challenge(&body)) {
        JellyError::Unauthorized { status: code, body }
    } else {
        JellyError::Api(format!("{status} {url}: {body}"))
    }
}

fn api_status_code(msg: &str) -> Option<u16> {
    let digits = msg.split(|c: char| !c.is_ascii_digit()).next()?;
    if digits.len() == 3 {
        digits.parse().ok()
    } else {
        None
    }
}

fn is_retryable_error(err: &JellyError) -> bool {
    match err {
        JellyError::Unauthorized { .. } => false,
        JellyError::Http(e) => e.is_timeout() || e.is_connect() || e.is_request(),
        JellyError::Api(msg) => matches!(api_status_code(msg), Some(502..=504)),
        _ => false,
    }
}

fn is_retryable_no_timeout(err: &JellyError) -> bool {
    match err {
        JellyError::Http(e) => !e.is_timeout() && (e.is_connect() || e.is_request()),
        JellyError::Api(msg) => matches!(api_status_code(msg), Some(502..=504)),
        _ => false,
    }
}

fn is_not_found_or_method_error(err: &JellyError) -> bool {
    match err {
        JellyError::Api(msg) => matches!(api_status_code(msg), Some(404 | 405)),
        _ => false,
    }
}

impl JellyfinClient {
    pub fn new(cfg: &Config) -> Result<Self> {
        // CoreELEC disables HTTP/2 (`<disablehttp2>true</disablehttp2>`) to avoid
        // reverse-proxy H2 resets dropping all concurrent streams at once.
        let http = Client::builder()
            .timeout(Duration::from_secs(cfg.http_timeout_secs))
            .http1_only()
            .use_rustls_tls()
            .build()?;
        let auth_http = Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .use_rustls_tls()
            .build()?;
        Ok(Self {
            http,
            auth_http,
            base: cfg.base_url().to_string(),
            configured_server_id: cfg
                .server_id
                .clone()
                .filter(|s| !s.is_empty()),
            resolved_server_id: Arc::new(std::sync::Mutex::new(None)),
            account_key_aliases: Arc::new(std::sync::Mutex::new(Vec::new())),
            user_id: cfg.user_id.clone(),
            auth: Arc::new(TokenStore::new(cfg)),
            device_id: cfg.device_id.clone(),
            device_name: cfg.device_name.clone(),
            playback_timeout: Duration::from_secs(cfg.playback_timeout_secs),
        })
    }

    fn device_info(&self) -> DeviceInfo {
        DeviceInfo {
            client_name: CLIENT_NAME.to_string(),
            device_name: self.device_name.clone(),
            device_id: self.device_id.clone(),
            client_version: CLIENT_VERSION.to_string(),
        }
    }

    /// Jellyfin 12 MediaBrowser Authorization header (values URL-encoded).
    pub fn authorization_header_with_token(&self, token: &str) -> String {
        let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        format!(
            "MediaBrowser Client=\"{}\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\", Token=\"{}\"",
            enc(CLIENT_NAME),
            enc(&self.device_name),
            enc(&self.device_id),
            enc(CLIENT_VERSION),
            enc(token),
        )
    }

    pub fn authorization_header(&self) -> String {
        let token = self.token();
        self.authorization_header_with_token(&token)
    }

    fn headers_with_token(&self, token: &str) -> Result<HeaderMap> {
        let mut h = HeaderMap::new();
        h.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&self.authorization_header_with_token(token))
                .map_err(|e| JellyError::Other(format!("auth header: {e}")))?,
        );
        Ok(h)
    }

    pub fn token(&self) -> String {
        self.auth.token()
    }

    pub fn auth_status(&self) -> AuthStatus {
        self.auth.status()
    }

    pub(crate) fn can_reauth(&self) -> bool {
        self.auth.can_reauth()
    }

    pub(crate) async fn note_rejected_after_refresh(&self, rejected_token: &str, status_code: u16) {
        self.auth
            .note_rejected_after_refresh(rejected_token, status_code)
            .await;
    }

    pub(crate) async fn is_token_auth_challenge(&self, token: &str) -> bool {
        if crate::auth::validate_credential_transport(&self.base).is_err() {
            return false;
        }
        let Ok(headers) = self.headers_with_token(token) else {
            return false;
        };
        let url = format!("{}/System/Info", self.base);
        let Ok(resp) = self
            .auth_http
            .get(&url)
            .headers(headers)
            .timeout(Duration::from_secs(5))
            .send()
            .await
        else {
            return false;
        };
        let code = resp.status().as_u16();
        if code == 401 {
            return true;
        }
        if code == 403 {
            let body = resp.text().await.unwrap_or_default();
            return is_two_factor_challenge(&body);
        }
        false
    }

    pub async fn ensure_token(&self) -> Result<()> {
        if self.token().is_empty() && self.auth.can_reauth() {
            let dev = self.device_info();
            self.auth
                .reauthenticate("", &self.auth_http, &self.base, &dev)
                .await?;
        }
        Ok(())
    }

    pub async fn reauth_after_unauthorized(&self, failed_token: &str) -> Result<bool> {
        let dev = self.device_info();
        self.auth
            .reauthenticate(failed_token, &self.auth_http, &self.base, &dev)
            .await
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    fn account_key_for(&self, resolved: Option<&str>) -> String {
        let identity = resolved
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.configured_server_id.clone())
            .unwrap_or_else(|| format!("endpoint:{}", self.base));
        format!("{identity}|{}", normalize_user_id(&self.user_id))
    }

    /// Replace the resolved server identity (shared across clones). Set at
    /// startup from the verified probe/fallback and refreshed whenever the
    /// library transition fence clears after an identity change. Resolving the
    /// endpoint fallback keeps the previous fallback key valid for accepted
    /// playback sessions; a real server identity change clears aliases.
    pub fn adopt_server_identity(&self, server_id: &str) {
        self.adopt_server_identity_with_alias(server_id, true);
    }

    /// Startup adoption retains the endpoint fallback alias only when the
    /// stored library identity confirms the same server.
    pub fn adopt_startup_server_identity(&self, server_id: &str, same_stored_library: bool) {
        self.adopt_server_identity_with_alias(server_id, same_stored_library);
    }

    pub fn endpoint_fallback_key(&self) -> String {
        self.account_key_for(None)
    }

    fn adopt_server_identity_with_alias(&self, server_id: &str, retain_endpoint_alias: bool) {
        if server_id.is_empty() {
            return;
        }
        let mut resolved = self
            .resolved_server_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous = resolved.clone();
        let previous_key = self.account_key_for(previous.as_deref());
        let new_key = self.account_key_for(Some(server_id));
        if previous_key != new_key {
            let mut aliases = self
                .account_key_aliases
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if retain_endpoint_alias
                && previous.is_none()
                && self.configured_server_id.is_none()
            {
                if aliases.len() >= 4 {
                    aliases.remove(0);
                }
                aliases.push(previous_key);
            } else {
                aliases.clear();
            }
        }
        *resolved = Some(server_id.to_string());
    }

    /// Identity of the account this client is configured for; echoed by the
    /// Kodi shim on playback events so events from a superseded account can be
    /// discarded during/after a transition.
    pub fn account_key(&self) -> String {
        let resolved = self
            .resolved_server_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.account_key_for(resolved.as_deref())
    }

    /// True when `key` matches the current account key or a retained alias for
    /// an accepted playback that began under the endpoint fallback.
    pub fn account_key_matches(&self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        if key == self.account_key() {
            return true;
        }
        self.account_key_aliases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|alias| alias == key)
    }

    async fn get_json_once<T: serde::de::DeserializeOwned>(
        &self,
        path_and_query: &str,
        token: &str,
    ) -> Result<T> {
        let url = format!("{}{}", self.base, path_and_query);
        let resp = self
            .http
            .get(&url)
            .headers(self.headers_with_token(token)?)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(map_status(status, &url, body));
        }
        let bytes = resp.bytes().await?;
        let parsed = serde_json::from_slice(&bytes)?;
        Ok(parsed)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path_and_query: &str) -> Result<T> {
        let token_used = self.token();
        match self.get_json_once(path_and_query, &token_used).await {
            Err(JellyError::Unauthorized { status, body }) if self.auth.can_reauth() => {
                if !self.reauth_after_unauthorized(&token_used).await? {
                    return Err(JellyError::Unauthorized { status, body });
                }
                let retry_token = self.token();
                match self.get_json_once(path_and_query, &retry_token).await {
                    Err(e @ JellyError::Unauthorized { status, .. }) => {
                        self.auth.note_rejected_after_refresh(&retry_token, status).await;
                        Err(e)
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    async fn post_json_once<T: serde::de::DeserializeOwned, B: serde::Serialize>(
        &self,
        path: &str,
        body: &B,
        timeout: Option<Duration>,
        token: &str,
    ) -> Result<T> {
        let url = format!("{}{}", self.base, path);
        let mut req = self
            .http
            .post(&url)
            .headers(self.headers_with_token(token)?)
            .json(body);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(map_status(status, &url, body));
        }
        let bytes = resp.bytes().await?;
        let parsed = serde_json::from_slice(&bytes)?;
        Ok(parsed)
    }

    async fn post_json<T: serde::de::DeserializeOwned, B: serde::Serialize>(
        &self,
        path: &str,
        body: &B,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let token_used = self.token();
        match self.post_json_once(path, body, timeout, &token_used).await {
            Err(JellyError::Unauthorized { status, body: err_body }) if self.auth.can_reauth() => {
                if !self.reauth_after_unauthorized(&token_used).await? {
                    return Err(JellyError::Unauthorized {
                        status,
                        body: err_body,
                    });
                }
                let retry_token = self.token();
                match self.post_json_once(path, body, timeout, &retry_token).await {
                    Err(e @ JellyError::Unauthorized { status, .. }) => {
                        self.auth.note_rejected_after_refresh(&retry_token, status).await;
                        Err(e)
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    async fn post_empty_once(
        &self,
        path: &str,
        body: &serde_json::Value,
        token: &str,
    ) -> Result<()> {
        let url = format!("{}{}", self.base, path);
        let resp = self
            .http
            .post(&url)
            .headers(self.headers_with_token(token)?)
            .json(body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(map_status(status, &url, text));
        }
        Ok(())
    }

    async fn post_empty(&self, path: &str, body: &serde_json::Value) -> Result<()> {
        let token_used = self.token();
        match self.post_empty_once(path, body, &token_used).await {
            Err(JellyError::Unauthorized { status, body: err_body }) if self.auth.can_reauth() => {
                if !self.reauth_after_unauthorized(&token_used).await? {
                    return Err(JellyError::Unauthorized {
                        status,
                        body: err_body,
                    });
                }
                let retry_token = self.token();
                match self.post_empty_once(path, body, &retry_token).await {
                    Err(e @ JellyError::Unauthorized { status, .. }) => {
                        self.auth.note_rejected_after_refresh(&retry_token, status).await;
                        Err(e)
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    async fn delete_empty_once(&self, path_and_query: &str, token: &str) -> Result<()> {
        let url = format!("{}{}", self.base, path_and_query);
        let resp = self
            .http
            .delete(&url)
            .headers(self.headers_with_token(token)?)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(map_status(status, &url, text));
        }
        Ok(())
    }

    async fn delete_empty(&self, path_and_query: &str) -> Result<()> {
        let token_used = self.token();
        match self.delete_empty_once(path_and_query, &token_used).await {
            Err(JellyError::Unauthorized { status, body: err_body }) if self.auth.can_reauth() => {
                if !self.reauth_after_unauthorized(&token_used).await? {
                    return Err(JellyError::Unauthorized {
                        status,
                        body: err_body,
                    });
                }
                let retry_token = self.token();
                match self.delete_empty_once(path_and_query, &retry_token).await {
                    Err(e @ JellyError::Unauthorized { status, .. }) => {
                        self.auth.note_rejected_after_refresh(&retry_token, status).await;
                        Err(e)
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    async fn get_json_retry<T: serde::de::DeserializeOwned>(
        &self,
        path_and_query: &str,
    ) -> Result<T> {
        const BACKOFF_MS: [u64; 2] = [300, 900];
        let mut attempt = 0;
        loop {
            match self.get_json(path_and_query).await {
                Ok(v) => return Ok(v),
                Err(e) if attempt < BACKOFF_MS.len() && is_retryable_error(&e) => {
                    let delay_ms = BACKOFF_MS[attempt];
                    attempt += 1;
                    warn!(
                        path = path_and_query,
                        attempt,
                        delay_ms,
                        error = %e,
                        "transient GET error; retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn post_empty_retry(&self, path: &str, body: &serde_json::Value) -> Result<()> {
        const BACKOFF_MS: [u64; 2] = [300, 900];
        let mut attempt = 0;
        loop {
            match self.post_empty(path, body).await {
                Ok(()) => return Ok(()),
                Err(e) if attempt < BACKOFF_MS.len() && is_retryable_error(&e) => {
                    let delay_ms = BACKOFF_MS[attempt];
                    attempt += 1;
                    warn!(
                        path,
                        attempt,
                        delay_ms,
                        error = %e,
                        "transient POST error; retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn public_server_info(&self) -> Result<PublicServerInfo> {
        let token = self.token();
        match self
            .get_json_once::<PublicServerInfo>("/System/Info/Public", &token)
            .await
        {
            Ok(info) => Ok(info),
            Err(JellyError::Http(e)) if e.is_connect() || e.is_timeout() => {
                Err(JellyError::Offline)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn ping(&self) -> Result<()> {
        self.public_server_info().await.map(|_| ())
    }

    /// Paginated library items (Movie/Series/Season/Episode/BoxSet).
    /// Only page 0 requests `TotalRecordCount` (avoids a full-table COUNT on every page).
    pub async fn get_item(&self, item_id: &str) -> Result<JellyfinItem> {
        let q = self.item_query(item_id);
        self.get_json_retry(&q).await
    }

    /// Single-attempt item fetch for latency-bounded optional lookups (PLAY metadata).
    pub async fn get_item_once(&self, item_id: &str) -> Result<JellyfinItem> {
        let q = self.item_query(item_id);
        self.get_json(&q).await
    }

    fn item_query(&self, item_id: &str) -> String {
        let fields = "DateCreated,PremiereDate,CommunityRating,OfficialRating,Genres,Studios,People,Overview,ProviderIds,RunTimeTicks,UserData,PrimaryVersionId,ParentId,SeriesId,SeasonId,ParentIndexNumber,IndexNumber,ProductionYear,MediaStreams,MediaSources,MediaSourceCount,Taglines,OriginalTitle,Tags,ProductionLocations,RemoteTrailers,SortName,Status,ImageTags,VoteCount";
        format!(
            "/Users/{}/Items/{}?Fields={}",
            self.user_id,
            urlencoding(item_id),
            urlencoding(fields)
        )
    }

    pub async fn media_intro(&self, item_id: &str) -> Result<(i64, i64)> {
        let q = format!("/MediaSegments/{}", urlencoding(item_id));
        let v: serde_json::Value = self.get_json(&q).await?;
        let empty = Vec::new();
        let arr = v
            .as_array()
            .or_else(|| v.get("Items").and_then(|i| i.as_array()))
            .unwrap_or(&empty);
        for seg in arr {
            let kind = seg.get("Type").and_then(|t| t.as_str()).unwrap_or("");
            if kind.eq_ignore_ascii_case("Intro") {
                let start = seg.get("StartTicks").and_then(|n| n.as_i64()).unwrap_or(0) / 10_000_000;
                let end = seg.get("EndTicks").and_then(|n| n.as_i64()).unwrap_or(0) / 10_000_000;
                return Ok((start, end));
            }
        }
        Ok((0, 0))
    }

    async fn adjacent_window(&self, series_id: &str, item_id: &str) -> Result<(bool, Option<JellyfinItem>)> {
        // AdjacentTo ignores Limit. With a user id it returns previous, current, and next.
        let adjacent = format!(
            "/Shows/{}/Episodes?UserId={}&AdjacentTo={}&IsMissing=false&IsVirtualUnaired=false&Fields=Overview,ProviderIds,ImageTags",
            urlencoding(series_id),
            self.user_id,
            urlencoding(item_id)
        );
        let window: ItemsEnvelope = self.get_json(&adjacent).await?;
        Ok(scan_adjacent_next(window.items, item_id))
    }

    /// Look up the next episode, falling back to sibling version IDs when Jellyfin's
    /// `/Shows/{id}/Episodes?AdjacentTo=` only indexes the canonical merged episode ID.
    pub async fn adjacent_next_with_alternates(
        &self,
        series_id: &str,
        item_id: &str,
        alternate_ids: &[String],
    ) -> Result<Option<JellyfinItem>> {
        let mut tried = Vec::with_capacity(1 + alternate_ids.len());
        for cand in std::iter::once(item_id).chain(alternate_ids.iter().map(String::as_str)) {
            if cand.is_empty() || tried.contains(&cand) {
                continue;
            }
            tried.push(cand);
            let (found, next) = self.adjacent_window(series_id, cand).await?;
            if found {
                return Ok(next);
            }
        }
        Ok(None)
    }

    /// Look up the next episode for `item_id`, fetching the item's sibling MediaSource IDs
    /// only if the direct `AdjacentTo` call did not find `item_id`.
    pub async fn adjacent_next_for_item(
        &self,
        series_id: &str,
        item_id: &str,
    ) -> Result<Option<JellyfinItem>> {
        let (found, next) = self.adjacent_window(series_id, item_id).await?;
        if found {
            return Ok(next);
        }
        let Ok(item) = self.get_item(item_id).await else {
            return Ok(None);
        };
        let alts = sibling_version_ids(item_id, Some(&item), &[]);
        if alts.is_empty() {
            return Ok(None);
        }
        for alt in &alts {
            let (alt_found, alt_next) = self.adjacent_window(series_id, alt).await?;
            if alt_found {
                return Ok(alt_next);
            }
        }
        Ok(None)
    }

    pub async fn mark_played(&self, item_id: &str) -> Result<()> {
        self.post_empty(
            &format!("/Users/{}/PlayedItems/{}", self.user_id, urlencoding(item_id)),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn mark_favorite(&self, item_id: &str) -> Result<()> {
        self.post_empty(
            &format!("/Users/{}/FavoriteItems/{}", self.user_id, urlencoding(item_id)),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn persons(&self, limit: u32) -> Result<ItemsEnvelope> {
        let q = format!(
            "/Persons?UserId={}&Limit={}&Recursive=true",
            self.user_id, limit
        );
        self.get_json_retry(&q).await
    }

    pub async fn items_page(
        &self,
        include_types: &str,
        start_index: u32,
        limit: u32,
        fields: &str,
    ) -> Result<ItemsEnvelope> {
        let enable_total = if start_index == 0 { "true" } else { "false" };
        let q = format!(
            "/Users/{}/Items?Recursive=true&IncludeItemTypes={}&StartIndex={}&Limit={}&Fields={}&EnableTotalRecordCount={}&ExcludeItemTypes=Person,Studio,Genre,LiveTvChannel",
            self.user_id,
            urlencoding(include_types),
            start_index,
            limit,
            urlencoding(fields),
            enable_total,
        );
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            match self.get_json(&q).await {
                Ok(env) => return Ok(env),
                Err(e) if attempts < 4 && !matches!(e, JellyError::Unauthorized { .. }) => {
                    warn!(
                        attempt = attempts,
                        error = %e,
                        start_index,
                        include_types,
                        "transient error fetching items page; retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(1500 * (attempts as u64))).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn views(&self) -> Result<Vec<LibraryView>> {
        let q = format!("/Users/{}/Views", self.user_id);
        let env: ViewsEnvelope = self.get_json_retry(&q).await?;
        Ok(env.items)
    }

    pub async fn resume(&self, limit: u32, fields: &str) -> Result<ItemsEnvelope> {
        let q = format!(
            "/UserItems/Resume?UserId={}&Limit={}&Fields={}&MediaTypes=Video&EnableTotalRecordCount=false",
            self.user_id,
            limit,
            urlencoding(fields),
        );
        self.get_json_retry(&q).await
    }

    pub async fn next_up(&self, limit: u32, fields: &str) -> Result<ItemsEnvelope> {
        let q = format!(
            "/Shows/NextUp?UserId={}&Limit={}&Fields={}&EnableResumable=false&EnableTotalRecordCount=false",
            self.user_id,
            limit,
            urlencoding(fields),
        );
        self.get_json_retry(&q).await
    }

    /// Deduplicated movie recommendations for this user, in category order.
    pub async fn movie_recommendations(
        &self,
        limit: u32,
        fields: &str,
    ) -> Result<Vec<JellyfinItem>> {
        const CATEGORY_LIMIT: u32 = 5;
        const ITEMS_PER_CATEGORY: u32 = 10;
        let q = format!(
            "/Movies/Recommendations?UserId={}&CategoryLimit={}&ItemLimit={}&Fields={}",
            self.user_id,
            CATEGORY_LIMIT,
            ITEMS_PER_CATEGORY,
            urlencoding(fields),
        );
        let groups: Vec<RecommendationGroup> = self.get_json_retry(&q).await?;
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for group in groups {
            for item in group.items {
                if item.item_type != "Movie" || !seen.insert(item.id.clone()) {
                    continue;
                }
                out.push(item);
                if out.len() >= limit as usize {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    pub async fn latest(
        &self,
        include_types: &str,
        limit: u32,
        fields: &str,
    ) -> Result<Vec<JellyfinItem>> {
        // GroupItems=false: Episode Latest otherwise collapses to Series folders.
        let q = format!(
            "/Users/{}/Items/Latest?Limit={}&IncludeItemTypes={}&Fields={}&GroupItems=false",
            self.user_id,
            limit,
            urlencoding(include_types),
            urlencoding(fields),
        );
        // Latest returns a bare array in JF 12.
        self.get_json_retry(&q).await
    }

    /// Filtered library query (IsResumable / IsFavorite / BoxSet lists for widgets).
    #[allow(clippy::too_many_arguments)]
    pub async fn items_filtered(
        &self,
        include_types: &str,
        filters: &str,
        sort_by: &str,
        sort_order: &str,
        limit: u32,
        start_index: u32,
        fields: &str,
    ) -> Result<ItemsEnvelope> {
        let mut q = format!(
            "/Users/{}/Items?Recursive=true&IncludeItemTypes={}&StartIndex={}&Limit={}&Fields={}&EnableTotalRecordCount=false&IsMissing=false",
            self.user_id,
            urlencoding(include_types),
            start_index,
            limit,
            urlencoding(fields),
        );
        if !filters.is_empty() {
            q.push_str(&format!("&Filters={}", urlencoding(filters)));
        }
        if !sort_by.is_empty() {
            q.push_str(&format!(
                "&SortBy={}&SortOrder={}",
                urlencoding(sort_by),
                urlencoding(if sort_order.is_empty() {
                    "Descending"
                } else {
                    sort_order
                })
            ));
        }
        self.get_json_retry(&q).await
    }

    pub async fn resume_typed(
        &self,
        include_types: &str,
        limit: u32,
        fields: &str,
    ) -> Result<ItemsEnvelope> {
        let q = format!(
            "/UserItems/Resume?UserId={}&Limit={}&Fields={}&MediaTypes=Video&IncludeItemTypes={}&EnableTotalRecordCount=false",
            self.user_id,
            limit,
            urlencoding(fields),
            urlencoding(include_types),
        );
        self.get_json_retry(&q).await
    }

    pub async fn search(
        &self,
        term: &str,
        include_types: &str,
        limit: u32,
        fields: &str,
    ) -> Result<ItemsEnvelope> {
        let q = format!(
            "/Users/{}/Items?Recursive=true&SearchTerm={}&IncludeItemTypes={}&Limit={}&Fields={}&EnableTotalRecordCount=false",
            self.user_id,
            urlencoding(term),
            urlencoding(include_types),
            limit,
            urlencoding(fields),
        );
        self.get_json_retry(&q).await
    }

    /// Children of a BoxSet / Series / Season (widget folder browse).
    pub async fn items_by_parent(
        &self,
        parent_id: &str,
        include_types: &str,
        limit: u32,
        fields: &str,
    ) -> Result<ItemsEnvelope> {
        let q = format!(
            "/Users/{}/Items?ParentId={}&Recursive=true&IncludeItemTypes={}&Limit={}&Fields={}&EnableTotalRecordCount=false&SortBy=SortName&SortOrder=Ascending&IsMissing=false",
            self.user_id,
            urlencoding(parent_id),
            urlencoding(include_types),
            limit,
            urlencoding(fields),
        );
        self.get_json_retry(&q).await
    }

    /// Paged children of a library view or parent folder.
    #[allow(clippy::too_many_arguments)]
    pub async fn items_by_parent_page(
        &self,
        parent_id: &str,
        include_types: &str,
        filters: &str,
        sort_by: &str,
        sort_order: &str,
        limit: u32,
        start_index: u32,
        fields: &str,
    ) -> Result<ItemsEnvelope> {
        let mut q = format!(
            "/Users/{}/Items?ParentId={}&Recursive=true&StartIndex={}&Limit={}&Fields={}&EnableTotalRecordCount=false&IsMissing=false",
            self.user_id,
            urlencoding(parent_id),
            start_index,
            limit,
            urlencoding(fields),
        );
        if !include_types.is_empty() {
            q.push_str(&format!("&IncludeItemTypes={}", urlencoding(include_types)));
        }
        if !filters.is_empty() {
            q.push_str(&format!("&Filters={}", urlencoding(filters)));
        }
        if !sort_by.is_empty() {
            q.push_str(&format!(
                "&SortBy={}&SortOrder={}",
                urlencoding(sort_by),
                urlencoding(if sort_order.is_empty() {
                    "Descending"
                } else {
                    sort_order
                })
            ));
        }
        self.get_json_retry(&q).await
    }

    /// Flat movie IDs inside a BoxSet (no Recursive scan, sort, or extra fields).
    /// Pages through all movies when a collection exceeds 300 entries.
    pub async fn boxset_movie_ids(&self, boxset_id: &str) -> Result<Vec<String>> {
        const PAGE: u32 = 300;
        const MAX_PAGES: u32 = 1_000;
        let mut start = 0u32;
        let mut pages = 0u32;
        let mut out = Vec::new();
        loop {
            let q = format!(
                "/Users/{}/Items?ParentId={}&IncludeItemTypes=Movie&StartIndex={start}&Limit={PAGE}&EnableTotalRecordCount=false",
                self.user_id,
                urlencoding(boxset_id),
            );
            let env: ItemsEnvelope = self.get_json(&q).await?;
            let n = env.items.len() as u32;
            out.extend(env.items.into_iter().map(|it| it.id));
            pages += 1;
            if n < PAGE {
                break;
            }
            if pages >= MAX_PAGES {
                return Err(JellyError::Other(format!(
                    "boxset {boxset_id} membership exceeds {} items; refusing truncated scan",
                    u64::from(PAGE) * u64::from(MAX_PAGES)
                )));
            }
            start = start.checked_add(PAGE).ok_or_else(|| {
                JellyError::Other(format!("boxset {boxset_id} pagination overflow"))
            })?;
        }
        Ok(out)
    }

    /// Batch media sources for multi-version items (chunks of ~50).
    /// Much faster than per-item GETs and avoids requesting MediaSources on every single-version item.
    pub async fn items_media_sources(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<(String, Vec<crate::jellyfin::types::MediaSource>)>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids_csv = item_ids.join(",");
        let q = format!(
            "/Users/{}/Items?Ids={}&Fields=MediaSources&EnableTotalRecordCount=false",
            self.user_id,
            urlencoding(&ids_csv),
        );
        let env: ItemsEnvelope = self.get_json(&q).await?;
        Ok(env
            .items
            .into_iter()
            .filter_map(|it| it.media_sources.map(|sources| (it.id, sources)))
            .collect())
    }

    pub async fn playback_info(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
        start_time_ticks: Option<i64>,
        audio_stream_index: Option<i32>,
        subtitle_stream_index: Option<i32>,
    ) -> Result<PlaybackInfoResponse> {
        // JF 12: prefer POST body; query params are obsolete.
        let mut body = serde_json::json!({
            "UserId": self.user_id,
            "EnableDirectPlay": true,
            "EnableDirectStream": true,
            "EnableTranscoding": true,
            "AllowVideoStreamCopy": true,
            "AllowAudioStreamCopy": true,
            "AutoOpenLiveStream": false,
            "DeviceProfile": device_profile_coreelec(),
        });
        if let Some(ticks) = start_time_ticks.filter(|t| *t > 0) {
            body["StartTimeTicks"] = serde_json::json!(ticks);
        }
        if let Some(index) = audio_stream_index {
            body["AudioStreamIndex"] = serde_json::json!(index);
        }
        if let Some(index) = subtitle_stream_index {
            body["SubtitleStreamIndex"] = serde_json::json!(index);
        }
        if let Some(msid) = media_source_id.filter(|s| !s.is_empty()) {
            body["MediaSourceId"] = serde_json::json!(msid);
        }
        let path = format!("/Items/{}/PlaybackInfo", urlencoding(item_id));
        let resp = self.post_playback_info(item_id, &path, &body).await?;
        if resp.media_sources.is_empty() && media_source_id.is_some_and(|s| !s.is_empty()) {
            warn!(
                item_id,
                media_source_id = media_source_id.unwrap_or(""),
                "PlaybackInfo returned no MediaSources for requested source; retrying without MediaSourceId"
            );
            if let Some(obj) = body.as_object_mut() {
                obj.remove("MediaSourceId");
                obj.remove("AudioStreamIndex");
                obj.remove("SubtitleStreamIndex");
            }
            return self.post_playback_info(item_id, &path, &body).await;
        }
        Ok(resp)
    }

    async fn post_playback_info(
        &self,
        item_id: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<PlaybackInfoResponse> {
        match self.post_json(path, body, Some(self.playback_timeout)).await {
            Ok(v) => Ok(v),
            Err(e) if is_retryable_no_timeout(&e) => {
                warn!(
                    item_id,
                    error = %e,
                    "transient PlaybackInfo error; retrying once"
                );
                tokio::time::sleep(Duration::from_millis(300)).await;
                self.post_json(path, body, Some(self.playback_timeout)).await
            }
            Err(e) => Err(e),
        }
    }

    pub async fn reporting_started(
        &self,
        item_id: &str,
        media_source_id: &str,
        play_session_id: &str,
        position_ticks: i64,
        play_method: &str,
    ) -> Result<()> {
        let method = if play_method.is_empty() {
            "DirectPlay"
        } else {
            play_method
        };
        let mut body = serde_json::json!({
            "ItemId": item_id,
            "CanSeek": true,
            "IsPaused": false,
            "IsMuted": false,
            "PlayMethod": method,
            "QueueableMediaTypes": "Video",
        });
        if position_ticks > 0 {
            body["PositionTicks"] = serde_json::json!(position_ticks);
        }
        if !media_source_id.is_empty() {
            body["MediaSourceId"] = serde_json::json!(media_source_id);
        }
        if !play_session_id.is_empty() {
            body["PlaySessionId"] = serde_json::json!(play_session_id);
        }
        self.post_empty("/Sessions/Playing", &body).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reporting_progress(
        &self,
        item_id: &str,
        media_source_id: &str,
        play_session_id: &str,
        position_ticks: i64,
        runtime_ticks: i64,
        is_paused: bool,
        play_method: &str,
    ) -> Result<()> {
        let method = if play_method.is_empty() {
            "DirectPlay"
        } else {
            play_method
        };
        let mut body = serde_json::json!({
            "ItemId": item_id,
            "PositionTicks": position_ticks,
            "IsPaused": is_paused,
            "CanSeek": true,
            "IsMuted": false,
            "PlayMethod": method,
            "EventName": if is_paused { "Pause" } else { "TimeUpdate" },
        });
        if !media_source_id.is_empty() {
            body["MediaSourceId"] = serde_json::json!(media_source_id);
        }
        if !play_session_id.is_empty() {
            body["PlaySessionId"] = serde_json::json!(play_session_id);
        }
        if runtime_ticks > 0 {
            body["RunTimeTicks"] = serde_json::json!(runtime_ticks);
        }
        self.post_empty("/Sessions/Playing/Progress", &body).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reporting_stopped(
        &self,
        item_id: &str,
        media_source_id: &str,
        play_session_id: &str,
        position_ticks: i64,
        runtime_ticks: i64,
        play_method: &str,
        failed: bool,
        next_media_type: &str,
    ) -> Result<()> {
        let method = if play_method.is_empty() {
            "DirectPlay"
        } else {
            play_method
        };
        let mut body = serde_json::json!({
            "ItemId": item_id,
            "PositionTicks": position_ticks,
            "PlayMethod": method,
            "Failed": failed,
        });
        if !media_source_id.is_empty() {
            body["MediaSourceId"] = serde_json::json!(media_source_id);
        }
        if !play_session_id.is_empty() {
            body["PlaySessionId"] = serde_json::json!(play_session_id);
        }
        if runtime_ticks > 0 {
            body["RunTimeTicks"] = serde_json::json!(runtime_ticks);
        }
        if next_media_type.is_empty() {
            body["NextMediaType"] = serde_json::Value::Null;
        } else {
            body["NextMediaType"] = serde_json::json!(next_media_type);
        }
        self.post_empty_retry("/Sessions/Playing/Stopped", &body)
            .await
    }

    pub async fn stop_transcode(&self, play_session_id: &str) -> Result<()> {
        let q = format!(
            "/Videos/ActiveEncodings?deviceId={}&playSessionId={}",
            urlencoding(&self.device_id),
            urlencoding(play_session_id)
        );
        self.delete_empty(&q).await
    }

    /// Kodi Sync Queue plugin delta (server already has plugin 16.x).
    pub async fn kodisync_items(&self, last_update_dt: &str) -> Result<KodiSyncQueueResponse> {
        let q = format!(
            "/Jellyfin.Plugin.KodiSyncQueue/{}/GetItems?LastUpdateDT={}",
            self.user_id,
            urlencoding(last_update_dt)
        );
        match self.get_json(&q).await {
            Ok(v) => Ok(v),
            Err(e) if is_not_found_or_method_error(&e) => {
                // Some builds expose lowercase plugin route variants.
                let q2 = format!(
                    "/Jellyfin.Plugin.KodiSyncQueue/{}/getItems?LastUpdateDT={}",
                    self.user_id,
                    urlencoding(last_update_dt)
                );
                self.get_json(&q2).await
            }
            Err(e) => Err(e),
        }
    }

    pub fn image_url_tagged(
        &self,
        item_id: &str,
        image_type: &str,
        max_width: u32,
        tag: Option<&str>,
    ) -> String {
        let mut url = format!(
            "{}/Items/{}/Images/{}?maxWidth={}&quality=90",
            self.base,
            encode_path_segment(item_id),
            encode_path_segment(image_type),
            max_width
        );
        if let Some(t) = tag
            && !t.is_empty()
        {
            url.push_str("&tag=");
            url.push_str(&urlencoding(t));
        }
        url
    }

    pub fn image_url(&self, item_id: &str, image_type: &str, max_width: u32) -> String {
        self.image_url_tagged(item_id, image_type, max_width, None)
    }

    pub fn websocket_url_with_token(&self, token: &str) -> String {
        let ws_base = if self.base.starts_with("https://") {
            self.base.replacen("https://", "wss://", 1)
        } else {
            self.base.replacen("http://", "ws://", 1)
        };
        // JF 12: capital-A ApiKey only (legacy api_key removed).
        format!(
            "{}/socket?ApiKey={}&DeviceId={}",
            ws_base.trim_end_matches('/'),
            urlencoding(token),
            urlencoding(&self.device_id)
        )
    }

    pub fn websocket_url(&self) -> String {
        let token = self.token();
        self.websocket_url_with_token(&token)
    }
}

fn urlencoding(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Device profile tuned for CoreELEC / Amlogic S905X4 (Direct Play first).
fn device_profile_coreelec() -> serde_json::Value {
    serde_json::json!({
        "Name": "jellykodi-rs-coreelec",
        "MaxStaticBitrate": 200_000_000,
        "MaxStreamingBitrate": 200_000_000,
        "DirectPlayProfiles": [
            { "Type": "Video", "Container": "mkv,mp4,mov,ts,m2ts,webm,avi,wmv,m4v", "VideoCodec": "h264,hevc,av1,vp9,mpeg2video,vc1,mpeg4", "AudioCodec": "aac,ac3,eac3,mp3,flac,truehd,dts,dca,opus,pcm,vorbis" },
            { "Type": "Audio" },
            { "Type": "Photo" }
        ],
        "TranscodingProfiles": [
            { "Type": "Video", "Container": "ts", "VideoCodec": "h264", "AudioCodec": "aac,ac3", "Protocol": "hls", "Context": "Streaming" }
        ],
        "ContainerProfiles": [],
        "CodecProfiles": [],
        "SubtitleProfiles": [
            { "Format": "srt", "Method": "External" },
            { "Format": "srt", "Method": "Embed" },
            { "Format": "subrip", "Method": "Embed" },
            { "Format": "subrip", "Method": "External" },
            { "Format": "ass", "Method": "Embed" },
            { "Format": "ass", "Method": "External" },
            { "Format": "ssa", "Method": "Embed" },
            { "Format": "ssa", "Method": "External" },
            { "Format": "pgssub", "Method": "Embed" },
            { "Format": "pgssub", "Method": "External" },
            { "Format": "pgs", "Method": "Embed" },
            { "Format": "pgs", "Method": "External" },
            { "Format": "dvdsub", "Method": "Embed" },
            { "Format": "dvdsub", "Method": "External" },
            { "Format": "vtt", "Method": "Embed" },
            { "Format": "vtt", "Method": "External" },
            { "Format": "sub", "Method": "Embed" },
            { "Format": "sub", "Method": "External" }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_profile_includes_embedded_subtitles() {
        let p = device_profile_coreelec();
        let subs = p["SubtitleProfiles"].as_array().expect("subtitle profiles");
        let formats: Vec<(String, String)> = subs
            .iter()
            .map(|s| {
                (
                    s["Format"].as_str().unwrap().to_string(),
                    s["Method"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert!(formats.contains(&("ass".into(), "Embed".into())));
        assert!(formats.contains(&("pgssub".into(), "Embed".into())));
        assert!(formats.contains(&("subrip".into(), "Embed".into())));
        assert!(formats.contains(&("dvdsub".into(), "Embed".into())));
    }

    #[test]
    fn startup_adoption_retains_endpoint_alias_only_for_same_stored_library() {
        let base = Config {
            access_token: "tok".into(),
            user_id: "u1".into(),
            ..Config::default()
        };
        let fresh = JellyfinClient::new(&base).unwrap();
        let endpoint_key = fresh.account_key();
        fresh.adopt_startup_server_identity("srv-b", false);
        assert_eq!(fresh.account_key(), "srv-b|u1");
        assert!(!fresh.account_key_matches(&endpoint_key));

        let same = JellyfinClient::new(&base).unwrap();
        let endpoint_key = same.account_key();
        same.adopt_startup_server_identity("srv-a", true);
        assert_eq!(same.account_key(), "srv-a|u1");
        assert!(same.account_key_matches(&endpoint_key));
    }

    #[test]
    fn account_key_uses_configured_or_adopted_identity_and_endpoint_fallback() {
        let base = Config {
            access_token: "tok".into(),
            user_id: "uid".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&base).unwrap();
        assert!(client.account_key().starts_with("endpoint:"));
        assert!(client.account_key().ends_with("|uid"));
        let endpoint_key = client.account_key();
        let clone = client.clone();
        client.adopt_server_identity("srv-a");
        assert_eq!(client.account_key(), "srv-a|uid");
        assert_eq!(
            clone.account_key(),
            "srv-a|uid",
            "cloned clients share the resolved identity"
        );
        assert!(
            client.account_key_matches(&endpoint_key),
            "accepted endpoint-fallback playback stays valid after identity resolution"
        );
        assert!(!client.account_key_matches("other|uid"));
        client.adopt_server_identity("srv-b");
        assert_eq!(
            client.account_key(),
            "srv-b|uid",
            "identity can be replaced after a transition"
        );
        assert!(
            !client.account_key_matches(&endpoint_key),
            "a real identity change clears fallback aliases"
        );

        let configured = Config {
            server_id: Some("srv-c".into()),
            ..base.clone()
        };
        let c2 = JellyfinClient::new(&configured).unwrap();
        assert_eq!(c2.account_key(), "srv-c|uid");
        let old_configured = c2.account_key();
        c2.adopt_server_identity("srv-d");
        assert_eq!(c2.account_key(), "srv-d|uid");
        assert!(
            !c2.account_key_matches(&old_configured),
            "a configured server change rejects old keys"
        );
        c2.adopt_server_identity("srv-e");
        assert_eq!(c2.account_key(), "srv-e|uid");

        let uuid = Config {
            user_id: "{AAAA-BBBB}".into(),
            ..base.clone()
        };
        let plain = Config {
            user_id: "aaaabbbb".into(),
            ..base
        };
        assert_eq!(
            JellyfinClient::new(&uuid).unwrap().account_key(),
            JellyfinClient::new(&plain).unwrap().account_key()
        );
    }

    #[test]
    fn auth_header_uses_mediabrowser_scheme() {
        let cfg = Config {
            access_token: "tok".into(),
            user_id: "uid".into(),
            device_id: "dev".into(),
            device_name: "CoreELEC".into(),
            ..Config::default()
        };
        let c = JellyfinClient::new(&cfg).unwrap();
        let h = c.authorization_header();
        assert!(h.starts_with("MediaBrowser "));
        assert!(h.contains("Token=\"tok\""));
        assert!(h.contains("Client=\"jellykodi-rs\""));
        assert!(!h.to_lowercase().contains("x-emby"));
    }

    #[test]
    fn websocket_url_uses_capital_apikey() {
        let cfg = Config {
            access_token: "abc".into(),
            user_id: "uid".into(),
            server_url: "https://jellyfin.example".into(),
            device_id: "d1".into(),
            ..Config::default()
        };
        let c = JellyfinClient::new(&cfg).unwrap();
        let u = c.websocket_url();
        assert!(u.starts_with("wss://"));
        assert!(u.contains("ApiKey=abc"));
        assert!(!u.contains("api_key="));
    }

    #[test]
    fn map_status_maps_401_and_403_challenge_to_unauthorized() {
        let e401 = map_status(reqwest::StatusCode::UNAUTHORIZED, "http://jf/x", "no".into());
        assert!(matches!(e401, JellyError::Unauthorized { status: 401, .. }));

        let e403_2fa = map_status(
            reqwest::StatusCode::FORBIDDEN,
            "http://jf/x",
            r#"{"twoFactorRequired":true}"#.into(),
        );
        assert!(matches!(e403_2fa, JellyError::Unauthorized { status: 403, .. }));

        let e403_perm = map_status(
            reqwest::StatusCode::FORBIDDEN,
            "http://jf/x",
            r#"{"Error":"Forbidden"}"#.into(),
        );
        assert!(matches!(e403_perm, JellyError::Api(_)));

        let e403_false = map_status(
            reqwest::StatusCode::FORBIDDEN,
            "http://jf/x",
            r#"{"twoFactorRequired":false}"#.into(),
        );
        assert!(matches!(e403_false, JellyError::Api(_)));

        let e500 = map_status(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "http://jf/x", "err".into());
        assert!(matches!(e500, JellyError::Api(_)));
    }

    #[tokio::test]
    async fn once_helpers_send_captured_token_when_store_rotates_concurrently() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut seen_auths = Vec::new();
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let auth_line = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or("")
                    .to_string();
                seen_auths.push(auth_line);
                let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            seen_auths
        });

        let cfg = Config {
            access_token: "live-tok".into(),
            user_id: "uid".into(),
            server_url: format!("http://{addr}"),
            device_id: "d1".into(),
            ..Config::default()
        };
        let c = JellyfinClient::new(&cfg).unwrap();

        // Even though store currently holds "live-tok", passing "captured-tok"
        // into get_json_once / post_json_once / post_empty_once must send "captured-tok".
        let _ = c.get_json_once::<serde_json::Value>("/x", "captured-tok").await;
        let _ = c
            .post_json_once::<serde_json::Value, _>("/y", &serde_json::json!({}), None, "captured-tok")
            .await;
        let _ = c
            .post_empty_once("/z", &serde_json::json!({}), "captured-tok")
            .await;

        let seen = srv.await.unwrap();
        assert_eq!(seen.len(), 3);
        for hdr in seen {
            assert!(hdr.contains("Token=\"captured-tok\""), "{hdr}");
            assert!(!hdr.contains("Token=\"live-tok\""), "{hdr}");
        }
    }

    #[test]
    fn websocket_url_with_token_uses_given_token() {
        let cfg = Config {
            access_token: "old".into(),
            user_id: "uid".into(),
            server_url: "https://jellyfin.example".into(),
            device_id: "d1".into(),
            ..Config::default()
        };
        let c = JellyfinClient::new(&cfg).unwrap();
        let u = c.websocket_url_with_token("rotated");
        assert!(u.contains("ApiKey=rotated"));
        assert!(!u.contains("ApiKey=old"));
    }

    #[test]
    fn stream_details_normalization() {
        let v_hdr = types::MediaStream {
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
        };
        assert_eq!(v_hdr.normalized_video_codec(), "hevc");
        assert_eq!(v_hdr.hdr_type(), "dolbyvision");
        assert_eq!(v_hdr.parsed_aspect_ratio(), 1.778);

        let a_atmos = types::MediaStream {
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
        };
        assert_eq!(a_atmos.normalized_audio_codec(), "truehd");
        assert_eq!(a_atmos.channels, Some(8));
    }

    #[test]
    fn adjacent_next_requires_current_item_and_distinguishes_seasons() {
        let episode = |id: &str, season| JellyfinItem {
            id: id.into(),
            parent_index: Some(season),
            index_number: Some(1),
            ..Default::default()
        };
        let current = episode("current", 0);
        let duplicate = episode("duplicate", 0);
        let next_season = episode("next-season", 1);
        assert!(
            pick_adjacent_next(vec![current.clone(), duplicate.clone()], "missing").is_none()
        );
        assert!(
            pick_adjacent_next(
                vec![next_season.clone(), current.clone(), duplicate.clone()],
                "current",
            )
            .is_none()
        );
        let next = pick_adjacent_next(vec![current, duplicate, next_season], "current").unwrap();
        assert_eq!(next.id, "next-season");
    }

    #[test]
    fn adjacent_next_skips_only_the_current_slot() {
        let item = |id: &str, season: Option<i32>, episode: Option<i32>| JellyfinItem {
            id: id.into(),
            parent_index: season,
            index_number: episode,
            ..Default::default()
        };
        let items = vec![
            item("prev", Some(1), Some(1)),
            item("ep_v1", Some(1), Some(2)),
            item("ep_v2", Some(1), Some(2)),
            item("real", Some(1), Some(3)),
        ];
        assert_eq!(pick_adjacent_next(items, "ep_v1").unwrap().id, "real");
        let open = vec![item("cur", None, Some(1)), item("same-number", None, Some(1)), item("later", Some(1), Some(2))];
        assert_eq!(pick_adjacent_next(open, "cur").unwrap().id, "same-number");
    }

    #[test]
    fn scan_adjacent_next_distinguishes_finale_from_missing_version_id() {
        let ep = |id: &str, season: i32, num: i32| JellyfinItem {
            id: id.into(),
            parent_index: Some(season),
            index_number: Some(num),
            ..Default::default()
        };
        let (found_missing, next_missing) = scan_adjacent_next(vec![], "alt-1080p");
        assert!(!found_missing);
        assert!(next_missing.is_none());

        let (found_finale, next_finale) =
            scan_adjacent_next(vec![ep("prev", 5, 7), ep("last", 5, 8)], "last");
        assert!(found_finale);
        assert!(next_finale.is_none());

        let (found_mid, next_mid) =
            scan_adjacent_next(vec![ep("s5e1", 5, 1), ep("s5e2", 5, 2)], "s5e1");
        assert!(found_mid);
        assert_eq!(next_mid.unwrap().id, "s5e2");
    }

    #[test]
    fn sibling_version_ids_dedupes_and_excludes_self() {
        let src = |id: &str| types::MediaSource {
            id: id.into(),
            path: None,
            container: None,
            size: None,
            bitrate: None,
            name: None,
            supports_direct_play: true,
            supports_direct_stream: true,
            direct_stream_url: None,
            transcoding_url: None,
            media_streams: None,
            default_audio_stream_index: None,
            default_subtitle_stream_index: None,
        };
        let item = JellyfinItem {
            id: "v1080".into(),
            primary_version_id: Some("v2160".into()),
            media_sources: Some(vec![src("v1080"), src("v2160"), src("v720")]),
            ..Default::default()
        };
        let info_sources = vec![src("v1080"), src("v2160"), src("vremux")];
        assert_eq!(
            sibling_version_ids("v1080", Some(&item), &info_sources),
            vec!["v2160", "v720", "vremux"]
        );
    }

    #[test]
    fn kodisync_queue_response_normalizes_jellyfin_plugin_payload() {
        let raw = serde_json::json!({
            "ItemsAdded": ["ep1", "ep2"],
            "ItemsUpdated": ["ep2", "ep3"],
            "UserDataChanged": [{"ItemId": "ep3"}, {"ItemId": "ep4"}],
            "ItemsRemoved": ["ep2", "ep5", "ep5"]
        });
        let parsed: types::KodiSyncQueueResponse = serde_json::from_value(raw).unwrap();
        let items = parsed.into_items();
        let summary: Vec<(String, String)> = items
            .into_iter()
            .map(|i| (i.item_id.unwrap(), i.change_type.unwrap()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("ep1".into(), "Added".into()),
                ("ep2".into(), "Added".into()),
                ("ep3".into(), "Updated".into()),
                ("ep4".into(), "UserDataChanged".into()),
                ("ep5".into(), "Removed".into()),
            ]
        );
    }

    #[test]
    fn image_url_encodes_and_appends_tag() {
        let cfg = Config {
            server_url: "http://example.invalid:8096".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();

        let tagged = client.image_url_tagged("a b/c", "Primary", 600, Some("abc 123"));
        assert_eq!(
            tagged,
            "http://example.invalid:8096/Items/a%20b%2Fc/Images/Primary?maxWidth=600&quality=90&tag=abc+123"
        );

        let none_tag = client.image_url_tagged("a b/c", "Primary", 600, None);
        assert_eq!(
            none_tag,
            "http://example.invalid:8096/Items/a%20b%2Fc/Images/Primary?maxWidth=600&quality=90"
        );

        let empty_tag = client.image_url_tagged("a b/c", "Primary", 600, Some(""));
        assert_eq!(empty_tag, none_tag);

        let untagged = client.image_url("a b/c", "Primary", 600);
        assert_eq!(untagged, none_tag);
    }

    #[test]
    fn kodisync_fallback_only_on_404_or_405() {
        assert!(is_not_found_or_method_error(&JellyError::Api(
            "404 Not Found http://jf/x: missing".into()
        )));
        assert!(is_not_found_or_method_error(&JellyError::Api(
            "405 Method Not Allowed http://jf/x: nope".into()
        )));
        assert!(!is_not_found_or_method_error(&JellyError::Api(
            "401 Unauthorized http://jf/x: denied".into()
        )));
        assert!(!is_not_found_or_method_error(&JellyError::Api(
            "500 Internal Server Error http://jf/x: boom".into()
        )));
        assert!(!is_not_found_or_method_error(&JellyError::Offline));
        assert!(!is_not_found_or_method_error(&JellyError::Unauthorized {
            status: 401,
            body: "expired".into(),
        }));
    }

    #[test]
    fn retryable_error_classification() {
        assert!(is_retryable_error(&JellyError::Api(
            "502 Bad Gateway http://jf/x: proxy".into()
        )));
        assert!(is_retryable_error(&JellyError::Api(
            "503 Service Unavailable http://jf/x: busy".into()
        )));
        assert!(is_retryable_error(&JellyError::Api(
            "504 Gateway Timeout http://jf/x: slow".into()
        )));
        assert!(!is_retryable_error(&JellyError::Api(
            "400 Bad Request http://jf/x: bad".into()
        )));
        assert!(!is_retryable_error(&JellyError::Api(
            "401 Unauthorized http://jf/x: no".into()
        )));
        assert!(!is_retryable_error(&JellyError::Api(
            "404 Not Found http://jf/x: missing".into()
        )));
        assert!(!is_retryable_error(&JellyError::Unauthorized {
            status: 401,
            body: "expired".into(),
        }));
    }

    #[tokio::test]
    async fn get_item_once_skips_retry_while_get_item_retries() {
        let mock = crate::testutil::spawn_mock_failing(Some("/Users/u1/Items/retry-item"));
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();

        assert!(client.get_item_once("retry-item").await.is_err());
        let once = mock
            .paths()
            .iter()
            .filter(|p| p.contains("/Users/u1/Items/retry-item"))
            .count();
        assert_eq!(once, 1, "optional item lookup must make a single attempt");

        assert!(client.get_item("retry-item").await.is_err());
        let total = mock
            .paths()
            .iter()
            .filter(|p| p.contains("/Users/u1/Items/retry-item"))
            .count();
        assert_eq!(total, 4, "sync get_item must keep its three attempts");
    }

    #[tokio::test]
    async fn widget_list_get_retries_transient_failure() {
        let mock = crate::testutil::spawn_mock_failing(Some("/UserItems/Resume"));
        let cfg = Config {
            server_url: mock.base.clone(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        assert!(client.resume(20, "Overview").await.is_err());
        let attempts = mock
            .paths()
            .iter()
            .filter(|p| p.contains("/UserItems/Resume"))
            .count();
        assert_eq!(attempts, 3, "widget list GET must retry transient errors");
    }

    async fn spawn_capture_server(
        count: usize,
        status: &str,
        body: &str,
    ) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_string();
        let response_body = body.to_string();
        let srv = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for _ in 0..count {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                let header_end;
                loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return bodies;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let len = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(str::trim)
                            .and_then(|v| v.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + len {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let parsed = if len > 0 {
                    serde_json::from_slice(&buf[header_end..header_end + len]).unwrap_or_default()
                } else {
                    serde_json::Value::Null
                };
                bodies.push(parsed);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            bodies
        });
        (format!("http://{addr}"), srv)
    }

    #[tokio::test]
    async fn playback_info_request_includes_start_ticks_and_track_indices() {
        let (base, srv) = spawn_capture_server(
            1,
            "200 OK",
            r#"{"MediaSources":[],"PlaySessionId":"ps"}"#,
        )
        .await;
        let cfg = Config {
            server_url: base,
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        client
            .playback_info("item", None, Some(1234), Some(1), Some(2))
            .await
            .unwrap();
        let bodies = srv.await.unwrap();
        assert_eq!(bodies[0]["StartTimeTicks"], 1234);
        assert_eq!(bodies[0]["AudioStreamIndex"], 1);
        assert_eq!(bodies[0]["SubtitleStreamIndex"], 2);
    }

    #[tokio::test]
    async fn playback_info_unscoped_retry_drops_source_specific_track_indices() {
        let (base, srv) = spawn_capture_server(
            2,
            "200 OK",
            r#"{"MediaSources":[],"PlaySessionId":"ps"}"#,
        )
        .await;
        let cfg = Config {
            server_url: base,
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        client
            .playback_info("item", Some("src-a"), Some(1234), Some(1), Some(2))
            .await
            .unwrap();
        let bodies = srv.await.unwrap();
        assert_eq!(bodies[0]["MediaSourceId"], "src-a");
        assert_eq!(bodies[0]["AudioStreamIndex"], 1);
        assert_eq!(bodies[0]["SubtitleStreamIndex"], 2);
        assert!(bodies[1].get("MediaSourceId").is_none());
        assert!(bodies[1].get("AudioStreamIndex").is_none());
        assert!(bodies[1].get("SubtitleStreamIndex").is_none());
        assert_eq!(bodies[1]["StartTimeTicks"], 1234);
    }

    #[tokio::test]
    async fn reporting_stopped_body_includes_failed_and_next_media_type() {
        let (base, srv) = spawn_capture_server(2, "204 No Content", "").await;
        let cfg = Config {
            server_url: base,
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        client
            .reporting_stopped("item", "ms", "ps", 100, 200, "DirectPlay", true, "Video")
            .await
            .unwrap();
        client
            .reporting_stopped("item", "ms", "ps", 100, 200, "DirectPlay", false, "")
            .await
            .unwrap();
        let bodies = srv.await.unwrap();
        assert_eq!(bodies[0]["Failed"], true);
        assert_eq!(bodies[0]["NextMediaType"], "Video");
        assert_eq!(bodies[1]["Failed"], false);
        assert!(bodies[1]["NextMediaType"].is_null());
    }
}
