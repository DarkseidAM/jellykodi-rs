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
    loop {
        match connect_and_serve(&client, &state).await {
            Ok(()) => {
                backoff = initial;
            }
            Err(e) => {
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

async fn connect_and_serve(client: &JellyfinClient, state: &Arc<AppState>) -> Result<()> {
    let token_used = client.token();
    let url = client.websocket_url_with_token(&token_used);
    info!("connecting websocket {}", url.split('?').next().unwrap_or(&url));
    let (ws, _) = match connect_async(&url).await {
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
                    match connect_async(&retry_url).await {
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
    let (mut write, mut read) = ws.split();

    while let Some(msg) = read.next().await {
        let msg = msg.map_err(|e| crate::error::JellyError::Other(format!("ws read: {e}")))?;
        match msg {
            Message::Text(text) => {
                handle_text(&text, &mut write, state).await?;
            }
            Message::Ping(p) => {
                write
                    .send(Message::Pong(p))
                    .await
                    .map_err(|e| crate::error::JellyError::Other(format!("ws pong: {e}")))?;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    Ok(())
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
            write
                .send(Message::Text(reply.to_string().into()))
                .await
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

        srv.await.unwrap();
    }
}
