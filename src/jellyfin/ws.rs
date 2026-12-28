//! Jellyfin 12 WebSocket client.
//! Uses `?ApiKey=` (capital A) and answers `ForceKeepAlive` with `KeepAlive`.

use super::JellyfinClient;
use crate::error::Result;
use crate::state::AppState;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::sync::Arc;
use tokio::time::sleep;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

const WS_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const WS_READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
const WS_HEALTHY_RESET_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

fn should_reset_backoff(elapsed: std::time::Duration, saw_message: bool) -> bool {
    elapsed >= WS_HEALTHY_RESET_AFTER && saw_message
}

fn initial_backoff(tuning: &crate::state::Tuning) -> std::time::Duration {
    tuning.ws_reconnect_initial.min(tuning.ws_reconnect_max)
}

fn next_backoff(current: std::time::Duration, max: std::time::Duration) -> std::time::Duration {
    current.saturating_mul(2).min(max)
}

pub async fn run_websocket_loop(client: JellyfinClient, state: Arc<AppState>) {
    let tuning = state.tuning();
    let initial = initial_backoff(&tuning);
    let mut backoff = initial;
    let mut had_disconnect = false;
    loop {
        match connect_and_serve(&client, &state, had_disconnect).await {
            Ok((elapsed, saw_message)) => {
                had_disconnect = true;
                state.set_online(false);
                if should_reset_backoff(elapsed, saw_message) {
                    backoff = initial;
                }
            }
            Err(e) => {
                had_disconnect = true;
                warn!("jellyfin websocket error: {e}");
                state.set_online(false);
            }
        }
        sleep(backoff).await;
        backoff = next_backoff(backoff, tuning.ws_reconnect_max);
    }
}

async fn is_ws_auth_challenge(
    client: &JellyfinClient,
    token_used: &str,
    resp: &tokio_tungstenite::tungstenite::http::Response<Option<Vec<u8>>>,
) -> bool {
    let status = resp.status().as_u16();
    if status == 401 {
        return true;
    }
    if status != 403 {
        return false;
    }
    if let Some(body) = resp.body().as_deref().and_then(|b| std::str::from_utf8(b).ok())
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
    {
        return v.get("twoFactorRequired").and_then(|b| b.as_bool()) == Some(true);
    }
    client.is_token_auth_challenge(token_used).await
}

async fn connect_and_serve(
    client: &JellyfinClient,
    state: &Arc<AppState>,
    had_disconnect: bool,
) -> Result<(std::time::Duration, bool)> {
    let token_used = client.token();
    let url = client.websocket_url_with_token(&token_used);
    info!("connecting websocket {}", url.split('?').next().unwrap_or(&url));
    let connect_res = tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_async(&url))
        .await
        .map_err(|_| crate::error::JellyError::Other("ws connect timeout".into()))?;
    let (ws, _) = match connect_res {
        Ok(res) => res,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            let status = resp.status().as_u16();
            if !is_ws_auth_challenge(client, &token_used, &resp).await {
                return Err(crate::error::JellyError::Api(format!(
                    "ws connect http {}",
                    resp.status()
                )));
            }
            if !client.can_reauth() {
                return Err(crate::error::JellyError::Unauthorized {
                    status,
                    body: "websocket handshake rejected".into(),
                });
            }
            warn!("websocket auth rejected ({status}) — re-authenticating");
            match client.reauth_after_unauthorized(&token_used).await {
                Ok(true) => {
                    let retry_token = client.token();
                    let retry_url = client.websocket_url_with_token(&retry_token);
                    let retry_res =
                        tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_async(&retry_url))
                            .await
                            .map_err(|_| {
                                crate::error::JellyError::Other("ws connect retry timeout".into())
                            })?;
                    match retry_res {
                        Ok(res) => res,
                        Err(tokio_tungstenite::tungstenite::Error::Http(retry_resp)) => {
                            let retry_status = retry_resp.status().as_u16();
                            if is_ws_auth_challenge(client, &retry_token, &retry_resp).await {
                                client
                                    .note_rejected_after_refresh(&retry_token, retry_status)
                                    .await;
                                return Err(crate::error::JellyError::Unauthorized {
                                    status: retry_status,
                                    body: "websocket handshake rejected after refresh".into(),
                                });
                            }
                            return Err(crate::error::JellyError::Api(format!(
                                "ws connect retry http {}",
                                retry_resp.status()
                            )));
                        }
                        Err(e) => {
                            return Err(crate::error::JellyError::Other(format!(
                                "ws connect retry: {e}"
                            )));
                        }
                    }
                }
                Ok(false) => {
                    return Err(crate::error::JellyError::Unauthorized {
                        status,
                        body: "websocket handshake rejected".into(),
                    });
                }
                Err(err) => {
                    warn!("websocket re-authentication failed: {err}");
                    return Err(crate::error::JellyError::Unauthorized {
                        status,
                        body: "websocket handshake rejected".into(),
                    });
                }
            }
        }
        Err(e) => {
            return Err(crate::error::JellyError::Other(format!("ws connect: {e}")));
        }
    };
    state.set_online(true);
    let connected_at = tokio::time::Instant::now();
    let mut saw_message = false;
    let mut catchup_pending = had_disconnect;
    let mut ping_sent = false;
    let (mut write, mut read) = ws.split();

    loop {
        let next = match tokio::time::timeout(WS_READ_IDLE_TIMEOUT, read.next()).await {
            Ok(item) => item,
            Err(_) => {
                if ping_sent {
                    return Err(crate::error::JellyError::Other(
                        "ws read idle timeout after ping".into(),
                    ));
                }
                tokio::time::timeout(WS_CONNECT_TIMEOUT, write.send(Message::Ping(vec![].into())))
                    .await
                    .map_err(|_| crate::error::JellyError::Other("ws ping send timeout".into()))?
                    .map_err(|e| crate::error::JellyError::Other(format!("ws ping: {e}")))?;
                ping_sent = true;
                continue;
            }
        };
        let Some(msg) = next else {
            break;
        };
        let msg = msg.map_err(|e| crate::error::JellyError::Other(format!("ws read: {e}")))?;
        ping_sent = false;
        match msg {
            Message::Text(text) => {
                saw_message = true;
                if catchup_pending {
                    state.delta_notify.notify_one();
                    catchup_pending = false;
                }
                handle_text(&text, &mut write, state).await?;
            }
            Message::Ping(p) => {
                saw_message = true;
                if catchup_pending {
                    state.delta_notify.notify_one();
                    catchup_pending = false;
                }
                tokio::time::timeout(WS_CONNECT_TIMEOUT, write.send(Message::Pong(p)))
                    .await
                    .map_err(|_| crate::error::JellyError::Other("ws pong send timeout".into()))?
                    .map_err(|e| crate::error::JellyError::Other(format!("ws pong: {e}")))?;
            }
            Message::Close(_) => break,
            _ => {
                saw_message = true;
                if catchup_pending {
                    state.delta_notify.notify_one();
                    catchup_pending = false;
                }
            }
        }
    }
    Ok((connected_at.elapsed(), saw_message))
}

async fn handle_text<S>(
    text: &str,
    write: &mut S,
    state: &Arc<AppState>,
) -> Result<()>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let msg_type = v
        .get("MessageType")
        .and_then(|x| x.as_str())
        .unwrap_or("");

    match msg_type {
        "ForceKeepAlive" | "KeepAlive" => {
            // JF 12: reply with KeepAlive JSON message.
            let reply = serde_json::json!({"MessageType": "KeepAlive"});
            tokio::time::timeout(
                WS_CONNECT_TIMEOUT,
                write.send(Message::Text(reply.to_string().into())),
            )
            .await
            .map_err(|_| crate::error::JellyError::Other("ws keepalive send timeout".into()))?
            .map_err(|e| crate::error::JellyError::Other(format!("ws keepalive: {e}")))?;
            debug!("ws keepalive answered");
        }
        "LibraryChanged" => {
            info!("LibraryChanged — queue delta sync + full widget refresh");
            state.mark_library_changed();
            state.delta_notify.notify_one();
        }
        "UserDataChanged" => {
            info!("UserDataChanged — refresh widgets + userdata delta");
            state.delta_notify.notify_one();
        }
        other => {
            debug!("ws message ignored: {other}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Tuning;
    use std::time::Duration;

    #[test]
    fn initial_backoff_is_clamped_to_the_configured_maximum() {
        let tuning = Tuning {
            ws_reconnect_initial: Duration::from_millis(1000),
            ws_reconnect_max: Duration::from_millis(200),
            ..Tuning::default()
        };
        assert_eq!(initial_backoff(&tuning), Duration::from_millis(200));
    }

    #[test]
    fn default_initial_backoff_is_unchanged() {
        let tuning = Tuning::default();
        assert_eq!(initial_backoff(&tuning), Duration::from_millis(1000));
    }

    #[test]
    fn next_backoff_doubles_and_clamps_to_the_configured_maximum() {
        assert_eq!(
            next_backoff(Duration::from_millis(500), Duration::from_millis(800)),
            Duration::from_millis(800)
        );
        assert_eq!(
            next_backoff(Duration::from_millis(500), Duration::from_secs(60)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn next_backoff_saturates_instead_of_overflowing() {
        let max = Duration::from_millis(u64::MAX);
        assert_eq!(next_backoff(Duration::MAX, max), max);
        assert_eq!(next_backoff(max, max), max);
    }

    #[test]
    fn close_immediately_does_not_reset_backoff() {
        assert!(!should_reset_backoff(Duration::from_millis(50), false));
    }

    #[test]
    fn healthy_session_resets_backoff() {
        assert!(should_reset_backoff(Duration::from_secs(31), true));
    }

    #[test]
    fn short_session_with_text_message_still_backs_off() {
        assert!(!should_reset_backoff(Duration::from_secs(1), true));
    }

    #[tokio::test]
    async fn ws_auth_challenge_handles_split_403_and_rejects_ordinary_403() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // 1. Probe for split 403 (client.is_token_auth_challenge -> GET /System/Info)
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = r#"{"twoFactorRequired":true}"#;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let cfg = crate::config::Config {
            access_token: "tok".into(),
            user_id: "uid".into(),
            server_url: format!("http://{addr}"),
            device_id: "d1".into(),
            ..crate::config::Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();

        // Empty body on tungstenite 403 (split TCP response) falls back to HTTP probe -> true.
        let split_resp = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(403)
            .body(None)
            .unwrap();
        assert!(is_ws_auth_challenge(&client, "tok", &split_resp).await);

        // Ordinary permission-denied 403 with JSON body -> false without reauth.
        let perm_resp = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(403)
            .body(Some(br#"{"Error":"Forbidden"}"#.to_vec()))
            .unwrap();
        assert!(!is_ws_auth_challenge(&client, "tok", &perm_resp).await);

        tokio::time::timeout(Duration::from_secs(5), srv)
            .await
            .expect("probe server timed out")
            .unwrap();
    }

    #[tokio::test]
    async fn connect_and_serve_handles_split_403_reauth_and_ordinary_403() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http_request(sock: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buf[..pos + 4]);
                    let content_len = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("Content-Length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + content_len {
                        break;
                    }
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        }

        // Case 1: Split 403 2FA challenge triggers reauth and WebSocket retry.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reauth_calls = Arc::new(AtomicUsize::new(0));
        let ws_retried = Arc::new(AtomicUsize::new(0));
        let reauth_srv = Arc::clone(&reauth_calls);
        let ws_retried_srv = Arc::clone(&ws_retried);

        let srv = tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut sock).await;
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /socket") && first_line.contains("ApiKey=old-tok") {
                    let body = r#"{"twoFactorRequired":true}"#;
                    let headers = format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    sock.write_all(headers.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.flush().await;
                } else if first_line.starts_with("GET /System/Info") {
                    let body = r#"{"twoFactorRequired":true}"#;
                    let resp = format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("POST /Users/AuthenticateByName") {
                    reauth_srv.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"AccessToken":"fresh-tok","User":{"Id":"uid"}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else if first_line.starts_with("GET /socket") && first_line.contains("ApiKey=fresh-tok") {
                    ws_retried_srv.fetch_add(1, Ordering::SeqCst);
                    let key = req
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("Sec-WebSocket-Key").then(|| v.trim())
                        })
                        .unwrap();
                    let accept =
                        tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    // Send a WebSocket Close frame so connect_and_serve returns Ok(()).
                    sock.write_all(&[0x88, 0x00]).await.unwrap();
                    sock.flush().await.unwrap();
                    break;
                } else {
                    panic!("unexpected request: {first_line}");
                }
            }
        });

        let cfg = crate::config::Config {
            access_token: "old-tok".into(),
            user_id: "uid".into(),
            server_url: format!("http://{addr}"),
            device_id: "d1".into(),
            username: Some("alice".into()),
            app_password: Some("app-pw".into()),
            ..crate::config::Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();

        connect_and_serve(&client, &state, false)
            .await
            .expect("split 403 2FA challenge should reauthenticate and retry websocket");
        srv.await.unwrap();
        assert_eq!(client.token(), "fresh-tok");
        assert_eq!(reauth_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ws_retried.load(Ordering::SeqCst), 1);

        // Case 2: Ordinary split 403 must NOT reauthenticate or retry.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let reauth_calls2 = Arc::new(AtomicUsize::new(0));
        let reauth_srv2 = Arc::clone(&reauth_calls2);

        let srv2 = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok(sock_res) =
                    tokio::time::timeout(Duration::from_millis(200), listener2.accept()).await
                else {
                    break;
                };
                let (mut sock, _) = sock_res.unwrap();
                let req = read_http_request(&mut sock).await;
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("POST /Users/AuthenticateByName") {
                    reauth_srv2.fetch_add(1, Ordering::SeqCst);
                }
                let body = r#"{"Error":"Forbidden"}"#;
                let headers = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(headers.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let cfg2 = crate::config::Config {
            access_token: "old-tok".into(),
            user_id: "uid".into(),
            server_url: format!("http://{addr2}"),
            device_id: "d1".into(),
            username: Some("alice".into()),
            app_password: Some("app-pw".into()),
            ..crate::config::Config::default()
        };
        let client2 = JellyfinClient::new(&cfg2).unwrap();
        let state2 = AppState::new();

        let err = connect_and_serve(&client2, &state2, false)
            .await
            .expect_err("ordinary 403 must fail without reauth");
        assert!(
            matches!(err, crate::error::JellyError::Api(_)),
            "expected JellyError::Api for ordinary 403, got: {err:?}"
        );
        srv2.await.unwrap();
        assert_eq!(client2.token(), "old-tok");
        assert_eq!(reauth_calls2.load(Ordering::SeqCst), 0);
    }
}
