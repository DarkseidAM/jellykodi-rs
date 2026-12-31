use crate::auth::{authenticate_by_name, DeviceInfo};
use crate::error::JellyError;
use crate::jellyfin::types::{AuthenticationResult, PublicServerInfo};
use crate::sync::schema::MapDb;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;
use url::{Host, Url};

pub const DISCOVERY_PORT: u16 = 7359;

#[derive(Debug, Clone, Serialize)]
pub struct SetupError {
    pub code: String,
    pub message: String,
}

impl SetupError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for SetupError {}

pub type SetupResult<T> = std::result::Result<T, SetupError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportClass {
    Https,
    LoopbackHttp,
    PrivateHttp,
    PublicHttp,
}

impl TransportClass {
    pub fn requires_confirmation(self) -> bool {
        self == Self::PrivateHttp
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredServer {
    pub name: String,
    pub address: String,
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupUser {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupAuth {
    pub access_token: String,
    pub user_id: String,
    pub user_name: String,
    pub server_id: String,
    pub server_name: String,
    pub store_password: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResult {
    pub server: PublicServerInfo,
    pub transport: TransportClass,
    pub requires_insecure_confirmation: bool,
    pub password_storable: bool,
}

#[derive(Debug, Clone)]
pub struct QuickConnectPrompt {
    pub code: String,
    pub secret: String,
}

#[derive(Debug, Deserialize)]
struct SetupUserRaw {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Name", default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct QuickConnectRaw {
    #[serde(rename = "Code", default)]
    code: String,
    #[serde(rename = "Secret", default)]
    secret: String,
    #[serde(rename = "Authenticated", default)]
    authenticated: bool,
}

#[derive(Debug, Deserialize)]
struct LoginInput {
    username: String,
    password: String,
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

pub fn classify_transport(base: &str) -> SetupResult<TransportClass> {
    let parsed = Url::parse(base)
        .map_err(|e| SetupError::new("invalid_url", format!("Invalid server URL: {e}")))?;
    match parsed.scheme() {
        "https" => Ok(TransportClass::Https),
        "http" => match parsed.host() {
            Some(Host::Ipv4(ip)) if ip.is_loopback() => Ok(TransportClass::LoopbackHttp),
            Some(Host::Ipv6(ip)) if ip.is_loopback() => Ok(TransportClass::LoopbackHttp),
            Some(Host::Domain(domain))
                if domain.eq_ignore_ascii_case("localhost") =>
            {
                Ok(TransportClass::LoopbackHttp)
            }
            Some(Host::Ipv4(ip)) if is_private_ip(IpAddr::V4(ip)) => {
                Ok(TransportClass::PrivateHttp)
            }
            Some(Host::Ipv6(ip)) if is_private_ip(IpAddr::V6(ip)) => {
                Ok(TransportClass::PrivateHttp)
            }
            Some(Host::Domain(domain))
                if domain.to_ascii_lowercase().ends_with(".local") =>
            {
                Ok(TransportClass::PrivateHttp)
            }
            _ => Ok(TransportClass::PublicHttp),
        },
        scheme => Err(SetupError::new(
            "invalid_url",
            format!("Unsupported URL scheme: {scheme}"),
        )),
    }
}

pub fn validate_setup_transport(
    base: &str,
    allow_private_http: bool,
) -> SetupResult<TransportClass> {
    let class = classify_transport(base)?;
    match class {
        TransportClass::PublicHttp => Err(SetupError::new(
            "insecure_transport_rejected",
            "Refusing to send credentials over public plain HTTP; use HTTPS.",
        )),
        TransportClass::PrivateHttp if !allow_private_http => Err(SetupError::new(
            "insecure_http_confirmation_required",
            "Confirm sending credentials over unencrypted private-network HTTP.",
        )),
        other => Ok(other),
    }
}

pub fn password_persistence_allowed(class: TransportClass) -> bool {
    matches!(class, TransportClass::Https | TransportClass::LoopbackHttp)
}

fn http_client() -> SetupResult<Client> {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .http1_only()
        .use_rustls_tls()
        .build()
        .map_err(|e| SetupError::new("http_client", format!("HTTP client error: {e}")))
}

fn device_info(device_id: &str, device_name: &str) -> DeviceInfo {
    DeviceInfo {
        client_name: "jellykodi-rs".to_string(),
        device_name: device_name.to_string(),
        device_id: device_id.to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn no_token_headers(device: &DeviceInfo) -> SetupResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&device.authorization_header_without_token())
            .map_err(|e| SetupError::new("auth_header", format!("Auth header error: {e}")))?,
    );
    Ok(headers)
}

fn map_jelly_error(err: JellyError, context: &str) -> SetupError {
    match err {
        JellyError::Unauthorized { .. } => {
            SetupError::new("login_rejected", "The server rejected the sign-in.")
        }
        JellyError::Offline => SetupError::new("server_unreachable", "The server is unreachable."),
        JellyError::Http(_) => SetupError::new("server_unreachable", "The server is unreachable."),
        JellyError::Json(_) | JellyError::Api(_) => {
            SetupError::new("invalid_response", format!("{context} failed."))
        }
        JellyError::Config(msg) => SetupError::new("invalid_config", msg),
        other => SetupError::new("setup_failed", other.to_string()),
    }
}

fn status_error(status: StatusCode, context: &str) -> SetupError {
    if status.as_u16() == 401 || status.as_u16() == 403 {
        SetupError::new("login_rejected", "The server rejected the sign-in.")
    } else {
        SetupError::new("invalid_response", format!("{context} failed ({status})."))
    }
}

fn trim_base(base: &str) -> &str {
    base.trim_end_matches('/')
}

pub async fn discover_servers(
    timeout: Duration,
    port: u16,
    target: Option<std::net::Ipv4Addr>,
) -> SetupResult<Vec<DiscoveredServer>> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| SetupError::new("discovery_failed", format!("Discovery socket: {e}")))?;
    socket
        .set_broadcast(true)
        .map_err(|e| SetupError::new("discovery_failed", format!("Broadcast: {e}")))?;
    let dest_ip = target.unwrap_or(std::net::Ipv4Addr::BROADCAST);
    socket
        .send_to(b"who is JellyfinServer?", (dest_ip, port))
        .await
        .map_err(|e| SetupError::new("discovery_failed", format!("Discovery send: {e}")))?;
    let deadline = Instant::now() + timeout;
    let mut found = BTreeMap::<(String, String), DiscoveredServer>::new();
    let mut buf = [0u8; 4096];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).min(Duration::from_millis(200));
        match tokio::time::timeout(wait, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => {
                let Ok(value) = serde_json::from_slice::<Value>(&buf[..n]) else {
                    continue;
                };
                let name = value
                    .get("Name")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("name").and_then(Value::as_str))
                    .unwrap_or("Jellyfin")
                    .to_string();
                let id = value
                    .get("Id")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("id").and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string();
                let address = value
                    .get("Address")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("address").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_string();
                if address.is_empty() {
                    continue;
                }
                let Ok(url) = Url::parse(&address) else {
                    continue;
                };
                if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                    continue;
                }
                found
                    .entry((id.clone(), address.clone()))
                    .or_insert(DiscoveredServer { name, address, id });
            }
            Ok(Err(_)) => break,
            Err(_) => {}
        }
    }
    let mut servers: Vec<_> = found.into_values().collect();
    servers.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.address.cmp(&b.address))
    });
    Ok(servers)
}

pub async fn probe_server(base: &str) -> SetupResult<PublicServerInfo> {
    let base = trim_base(base);
    let client = http_client()?;
    let device = device_info("jellykodi-coreelec", "CoreELEC");
    let url = format!("{base}/System/Info/Public");
    let resp = client
        .get(&url)
        .headers(no_token_headers(&device)?)
        .send()
        .await
        .map_err(|e| SetupError::new("server_unreachable", format!("Server unreachable: {e}")))?;
    if !resp.status().is_success() {
        return Err(status_error(resp.status(), "Server probe"));
    }
    let info: PublicServerInfo = resp
        .json()
        .await
        .map_err(|e| SetupError::new("invalid_response", format!("Server probe: {e}")))?;
    if info.id.is_empty() {
        return Err(SetupError::new(
            "invalid_response",
            "Server did not return a Jellyfin server ID.",
        ));
    }
    Ok(info)
}

pub async fn list_public_users(base: &str) -> SetupResult<Vec<SetupUser>> {
    let base = trim_base(base);
    let client = http_client()?;
    let device = device_info("jellykodi-coreelec", "CoreELEC");
    let url = format!("{base}/Users/Public");
    let resp = client
        .get(&url)
        .headers(no_token_headers(&device)?)
        .send()
        .await
        .map_err(|e| SetupError::new("server_unreachable", format!("Server unreachable: {e}")))?;
    if !resp.status().is_success() {
        return Err(status_error(resp.status(), "User list"));
    }
    let raw: Vec<SetupUserRaw> = resp
        .json()
        .await
        .map_err(|e| SetupError::new("invalid_response", format!("User list: {e}")))?;
    Ok(raw
        .into_iter()
        .map(|u| SetupUser {
            id: u.id,
            name: if u.name.is_empty() {
                "Unnamed user".to_string()
            } else {
                u.name
            },
        })
        .collect())
}

pub async fn login_with_password(
    base: &str,
    device_id: &str,
    device_name: &str,
    username: &str,
    password: &str,
    allow_private_http: bool,
) -> SetupResult<SetupAuth> {
    let class = validate_setup_transport(base, allow_private_http)?;
    let client = http_client()?;
    let dev = device_info(device_id, device_name);
    let parsed = authenticate_by_name(&client, trim_base(base), &dev, username, password)
        .await
        .map_err(|e| map_jelly_error(e, "Sign-in"))?;
    if parsed.access_token.is_empty() {
        return Err(SetupError::new(
            "invalid_response",
            "Server returned an empty access token.",
        ));
    }
    let info = probe_server(base).await.ok();
    let server_id = info
        .as_ref()
        .map(|i| i.id.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| parsed.server_id.clone())
        .unwrap_or_default();
    if server_id.is_empty() {
        return Err(SetupError::new(
            "invalid_response",
            "Server did not return a Jellyfin server ID.",
        ));
    }
    Ok(SetupAuth {
        access_token: parsed.access_token,
        user_id: parsed.user.id,
        user_name: parsed.user.name,
        server_id,
        server_name: info.map(|i| i.server_name).unwrap_or_default(),
        store_password: password_persistence_allowed(class),
    })
}

pub async fn quick_connect_initiate(
    base: &str,
    device_id: &str,
    device_name: &str,
    allow_private_http: bool,
) -> SetupResult<QuickConnectPrompt> {
    validate_setup_transport(base, allow_private_http)?;
    let client = http_client()?;
    let dev = device_info(device_id, device_name);
    let url = format!("{}/QuickConnect/Initiate", trim_base(base));
    let resp = client
        .post(&url)
        .headers(no_token_headers(&dev)?)
        .json(&json!({}))
        .send()
        .await
        .map_err(|e| SetupError::new("server_unreachable", format!("Server unreachable: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        if matches!(status.as_u16(), 400 | 401 | 403 | 404 | 405) {
            return Err(SetupError::new(
                "quick_connect_disabled",
                "Quick Connect is disabled on this server.",
            ));
        }
        return Err(SetupError::new(
            "invalid_response",
            format!("Quick Connect initiate failed ({status})."),
        ));
    }
    let parsed: QuickConnectRaw = resp
        .json()
        .await
        .map_err(|e| SetupError::new("invalid_response", format!("Quick Connect: {e}")))?;
    if parsed.code.is_empty() || parsed.secret.is_empty() {
        return Err(SetupError::new(
            "invalid_response",
            "Quick Connect response was incomplete.",
        ));
    }
    Ok(QuickConnectPrompt {
        code: parsed.code,
        secret: parsed.secret,
    })
}

pub async fn quick_connect_poll(
    base: &str,
    device_id: &str,
    device_name: &str,
    secret: &str,
) -> SetupResult<bool> {
    let client = http_client()?;
    let dev = device_info(device_id, device_name);
    let encoded: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
    let url = format!(
        "{}/QuickConnect/Connect?secret={encoded}",
        trim_base(base)
    );
    let resp = client
        .get(&url)
        .headers(no_token_headers(&dev)?)
        .send()
        .await
        .map_err(|_| SetupError::new("server_unreachable", "The server is unreachable."))?;
    if !resp.status().is_success() {
        return Err(status_error(resp.status(), "Quick Connect status"));
    }
    let parsed: QuickConnectRaw = resp
        .json()
        .await
        .map_err(|_| {
            SetupError::new(
                "invalid_response",
                "Quick Connect status check returned an invalid response.",
            )
        })?;
    Ok(parsed.authenticated)
}

pub async fn quick_connect_exchange(
    base: &str,
    device_id: &str,
    device_name: &str,
    secret: &str,
) -> SetupResult<SetupAuth> {
    let client = http_client()?;
    let dev = device_info(device_id, device_name);
    let url = format!("{}/Users/AuthenticateWithQuickConnect", trim_base(base));
    let resp = client
        .post(&url)
        .headers(no_token_headers(&dev)?)
        .json(&json!({ "Secret": secret }))
        .send()
        .await
        .map_err(|e| SetupError::new("server_unreachable", format!("Server unreachable: {e}")))?;
    if !resp.status().is_success() {
        return Err(status_error(resp.status(), "Quick Connect sign-in"));
    }
    let parsed: AuthenticationResult = resp
        .json()
        .await
        .map_err(|e| SetupError::new("invalid_response", format!("Quick Connect: {e}")))?;
    if parsed.access_token.is_empty() {
        return Err(SetupError::new(
            "invalid_response",
            "Server returned an empty access token.",
        ));
    }
    let info = probe_server(base).await.ok();
    let server_id = info
        .as_ref()
        .map(|i| i.id.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| parsed.server_id.clone())
        .unwrap_or_default();
    if server_id.is_empty() {
        return Err(SetupError::new(
            "invalid_response",
            "Server did not return a Jellyfin server ID.",
        ));
    }
    Ok(SetupAuth {
        access_token: parsed.access_token,
        user_id: parsed.user.id,
        user_name: parsed.user.name,
        server_id,
        server_name: info.map(|i| i.server_name).unwrap_or_default(),
        store_password: false,
    })
}

async fn wait_for_quick_connect(
    base: &str,
    device_id: &str,
    device_name: &str,
    prompt: &QuickConnectPrompt,
    timeout: Duration,
) -> SetupResult<SetupAuth> {
    let deadline = Instant::now() + timeout;
    let timeout_err = || {
        SetupError::new(
            "timeout",
            "Quick Connect timed out. Start the wizard again to get a new code.",
        )
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_err());
        }
        let authenticated = tokio::time::timeout(
            remaining,
            quick_connect_poll(base, device_id, device_name, &prompt.secret),
        )
        .await
        .map_err(|_| timeout_err())??;
        if authenticated {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timeout_err());
            }
            return match tokio::time::timeout(
                remaining,
                quick_connect_exchange(base, device_id, device_name, &prompt.secret),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(timeout_err()),
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_err());
        }
        tokio::time::sleep(remaining.min(Duration::from_secs(1))).await;
    }
}

pub async fn library_status(map_db: &Path) -> SetupResult<Value> {
    let map_path = map_db.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let _map_guard = crate::sync::schema::acquire_map_read_guard(&map_path).map_err(|e| {
            SetupError::new("library_read_failed", format!("Library read failed: {e}"))
        })?;
        let present = map_path.try_exists().map_err(|e| {
            SetupError::new("library_read_failed", format!("Library read failed: {e}"))
        })?;
        if !present {
            return Ok(json!({
                "present": false,
                "count": 0,
                "server_id": Value::Null,
                "user_id": Value::Null,
                "server_url": Value::Null,
            }));
        }
        let (count, identity) = MapDb::library_snapshot(&map_path).map_err(|e| {
            SetupError::new("library_read_failed", format!("Library read failed: {e}"))
        })?;
        Ok(match identity {
            Some(ident) => json!({
                "present": true,
                "count": count,
                "server_id": ident.server_id,
                "user_id": ident.user_id,
                "server_url": ident.server_url,
            }),
            None => json!({
                "present": true,
                "count": count,
                "server_id": Value::Null,
                "user_id": Value::Null,
                "server_url": Value::Null,
            }),
        })
    })
    .await
    .map_err(|e| SetupError::new("library_read_failed", format!("Library read failed: {e}")))?
}

fn parse_flags(args: &[String]) -> SetupResult<(String, BTreeMap<String, String>)> {
    let Some(command) = args.first() else {
        return Err(SetupError::new("usage", "Missing setup command."));
    };
    let mut flags = BTreeMap::new();
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with("--") {
            return Err(SetupError::new(
                "usage",
                format!("Unexpected argument: {arg}"),
            ));
        }
        let key = arg.trim_start_matches("--");
        if key == "allow-private-http" {
            flags.insert(key.to_string(), "true".to_string());
            i += 1;
            continue;
        }
        let Some(value) = args.get(i + 1) else {
            return Err(SetupError::new(
                "usage",
                format!("Missing value for --{key}"),
            ));
        };
        flags.insert(key.to_string(), value.clone());
        i += 2;
    }
    Ok((command.clone(), flags))
}

fn flag<'a>(flags: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    flags.get(key).map(String::as_str)
}

fn require_flag<'a>(
    flags: &'a BTreeMap<String, String>,
    key: &str,
) -> SetupResult<&'a str> {
    flag(flags, key).ok_or_else(|| SetupError::new("usage", format!("Missing --{key}")))
}

fn flag_bool(flags: &BTreeMap<String, String>, key: &str) -> bool {
    flag(flags, key) == Some("true")
}

fn flag_u64(flags: &BTreeMap<String, String>, key: &str, default: u64) -> SetupResult<u64> {
    match flag(flags, key) {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| SetupError::new("usage", format!("Invalid --{key}: {raw}"))),
        None => Ok(default),
    }
}

fn flag_u16(flags: &BTreeMap<String, String>, key: &str, default: u16) -> SetupResult<u16> {
    match flag(flags, key) {
        Some(raw) => raw
            .parse::<u16>()
            .map_err(|_| SetupError::new("usage", format!("Invalid --{key}: {raw}"))),
        None => Ok(default),
    }
}

fn device_from_flags(flags: &BTreeMap<String, String>) -> (String, String) {
    (
        flag(flags, "device-id")
            .unwrap_or("jellykodi-coreelec")
            .to_string(),
        flag(flags, "device-name").unwrap_or("CoreELEC").to_string(),
    )
}

fn print_json<T: Serialize>(value: &T) {
    if let Ok(line) = serde_json::to_string(value) {
        println!("{line}");
        let _ = std::io::stdout().flush();
    }
}

fn print_error(err: &SetupError) {
    print_json(&json!({
        "event": "error",
        "code": err.code,
        "message": err.message,
    }));
}

fn read_login_input() -> SetupResult<LoginInput> {
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .map_err(|e| SetupError::new("stdin", format!("Read credentials: {e}")))?;
    serde_json::from_str(&raw)
        .map_err(|e| SetupError::new("usage", format!("Invalid login input: {e}")))
}

async fn run_command(command: &str, flags: &BTreeMap<String, String>) -> SetupResult<()> {
    match command {
        "discover" => {
            let timeout = flag_u64(flags, "timeout-secs", 4)?;
            let port = flag_u16(flags, "discovery-port", DISCOVERY_PORT)?;
            let target = match flag(flags, "discovery-target") {
                Some(raw) => Some(
                    raw.parse::<std::net::Ipv4Addr>()
                        .map_err(|_| SetupError::new("usage", "Invalid --discovery-target"))?,
                ),
                None => None,
            };
            let servers = discover_servers(Duration::from_secs(timeout), port, target).await?;
            print_json(&servers);
        }
        "probe" => {
            let url = require_flag(flags, "url")?;
            let transport = classify_transport(url)?;
            let server = probe_server(url).await?;
            print_json(&ProbeResult {
                server,
                transport,
                requires_insecure_confirmation: transport.requires_confirmation(),
                password_storable: password_persistence_allowed(transport),
            });
        }
        "users" => {
            let url = require_flag(flags, "url")?;
            let users = list_public_users(url).await?;
            print_json(&users);
        }
        "login" => {
            let url = require_flag(flags, "url")?;
            let (device_id, device_name) = device_from_flags(flags);
            let input = read_login_input()?;
            let auth = login_with_password(
                url,
                &device_id,
                &device_name,
                &input.username,
                &input.password,
                flag_bool(flags, "allow-private-http"),
            )
            .await?;
            print_json(&auth);
        }
        "quick-connect" => {
            let url = require_flag(flags, "url")?;
            let (device_id, device_name) = device_from_flags(flags);
            let allow_private = flag_bool(flags, "allow-private-http");
            let timeout = Duration::from_secs(flag_u64(flags, "timeout-secs", 60)?);
            let prompt =
                quick_connect_initiate(url, &device_id, &device_name, allow_private).await?;
            print_json(&json!({
                "event": "prompt",
                "code": prompt.code,
                "server_url": trim_base(url),
            }));
            let auth =
                wait_for_quick_connect(url, &device_id, &device_name, &prompt, timeout).await?;
            let mut value = serde_json::to_value(&auth).map_err(|e| {
                SetupError::new("serialize_failed", format!("Serialize result: {e}"))
            })?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("event".to_string(), Value::String("done".to_string()));
            }
            print_json(&value);
        }
        "library" => {
            let map_db = require_flag(flags, "map-db")?;
            let status = library_status(Path::new(map_db)).await?;
            print_json(&status);
        }
        "mark-rebuild" => {
            let map_db = require_flag(flags, "map-db")?;
            let map_path = Path::new(map_db);
            let _swap_lock =
                crate::sync::schema::acquire_map_swap_lock(map_path).map_err(|e| {
                    SetupError::new(
                        "library_write_failed",
                        format!("Library write failed: {e}"),
                    )
                })?;
            let token = uuid::Uuid::new_v4().simple().to_string();
            MapDb::set_meta_durable(map_path, "force_rebuild", &token).map_err(|e| {
                SetupError::new("library_write_failed", format!("Library write failed: {e}"))
            })?;
            print_json(&json!({"ok": true}));
        }
        other => {
            return Err(SetupError::new(
                "usage",
                format!("Unknown setup command: {other}"),
            ));
        }
    }
    Ok(())
}

pub async fn run_cli(args: &[String]) -> i32 {
    let outcome = match parse_flags(args) {
        Ok((command, flags)) => run_command(&command, &flags).await,
        Err(e) => Err(e),
    };
    match outcome {
        Ok(()) => 0,
        Err(e) => {
            print_error(&e);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_https_and_http_hosts() {
        assert_eq!(
            classify_transport("https://jellyfin.example.com").unwrap(),
            TransportClass::Https
        );
        assert_eq!(
            classify_transport("http://127.0.0.1:8096").unwrap(),
            TransportClass::LoopbackHttp
        );
        assert_eq!(
            classify_transport("http://localhost:8096").unwrap(),
            TransportClass::LoopbackHttp
        );
        assert_eq!(
            classify_transport("http://[::1]:8096").unwrap(),
            TransportClass::LoopbackHttp
        );
        assert_eq!(
            classify_transport("http://192.168.1.10:8096").unwrap(),
            TransportClass::PrivateHttp
        );
        assert_eq!(
            classify_transport("http://10.0.0.5:8096").unwrap(),
            TransportClass::PrivateHttp
        );
        assert_eq!(
            classify_transport("http://jellyfin.local:8096").unwrap(),
            TransportClass::PrivateHttp
        );
        assert_eq!(
            classify_transport("http://jellyfin.example.com:8096").unwrap(),
            TransportClass::PublicHttp
        );
    }

    #[test]
    fn private_http_requires_confirmation_and_never_stores_password() {
        let err = validate_setup_transport("http://192.168.1.10:8096", false).unwrap_err();
        assert_eq!(err.code, "insecure_http_confirmation_required");
        let class = validate_setup_transport("http://192.168.1.10:8096", true).unwrap();
        assert_eq!(class, TransportClass::PrivateHttp);
        assert!(!password_persistence_allowed(class));
        assert!(password_persistence_allowed(TransportClass::Https));
        assert!(password_persistence_allowed(TransportClass::LoopbackHttp));
        let err = validate_setup_transport("http://jellyfin.example.com", true).unwrap_err();
        assert_eq!(err.code, "insecure_transport_rejected");
    }

    #[test]
    fn parse_flags_handles_bool_and_value_flags() {
        let args = vec![
            "login".to_string(),
            "--url".to_string(),
            "https://jf.test".to_string(),
            "--allow-private-http".to_string(),
            "--device-id".to_string(),
            "dev-1".to_string(),
        ];
        let (command, flags) = parse_flags(&args).unwrap();
        assert_eq!(command, "login");
        assert_eq!(flag(&flags, "url"), Some("https://jf.test"));
        assert!(flag_bool(&flags, "allow-private-http"));
        assert_eq!(flag(&flags, "device-id"), Some("dev-1"));
    }

    #[tokio::test]
    async fn library_status_reports_unreadable_map_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let blocker = temp.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let err = library_status(&blocker.join("jellykodi_map.db"))
            .await
            .unwrap_err();
        assert_eq!(err.code, "library_read_failed");
    }

    #[tokio::test]
    async fn discovery_parses_deduplicates_and_ignores_malformed_packets() {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (_, peer) = listener.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..22], b"who is JellyfinServer?");
            let payload = json!({
                "Name": "Test Server",
                "Address": "http://127.0.0.1:8096",
                "Id": "srv-1"
            });
            listener
                .send_to(payload.to_string().as_bytes(), peer)
                .await
                .unwrap();
            listener.send_to(b"not json", peer).await.unwrap();
            listener
                .send_to(payload.to_string().as_bytes(), peer)
                .await
                .unwrap();
        });
        let servers = discover_servers(
            Duration::from_millis(500),
            port,
            Some(std::net::Ipv4Addr::LOCALHOST),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "Test Server");
        assert_eq!(servers[0].id, "srv-1");
        assert_eq!(servers[0].address, "http://127.0.0.1:8096");
    }

    #[tokio::test]
    async fn quick_connect_poll_error_does_not_expose_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let secret = "super-secret-quick-connect";
        for malformed in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                if malformed {
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnot",
                        )
                        .await;
                } else {
                    drop(stream);
                }
            });
            let err = quick_connect_poll(
                &format!("http://{addr}"),
                "device-1",
                "CoreELEC",
                secret,
            )
            .await
            .unwrap_err();
            let emitted = json!({
                "event": "error",
                "code": err.code,
                "message": err.message,
            })
            .to_string();
            assert!(!emitted.contains(secret), "secret leaked: {emitted}");
            assert!(!err.message.contains(secret));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn quick_connect_wait_bounds_stalled_poll_by_deadline() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    drop(stream);
                });
            }
        });
        let prompt = QuickConnectPrompt {
            code: "000001".to_string(),
            secret: "sec".to_string(),
        };
        let started = Instant::now();
        let err = wait_for_quick_connect(
            &format!("http://{addr}"),
            "device-1",
            "CoreELEC",
            &prompt,
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pairing exceeded its deadline: {:?}",
            started.elapsed()
        );
        server.abort();
    }
}
