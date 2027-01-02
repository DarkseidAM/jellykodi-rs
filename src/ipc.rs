use crate::error::{JellyError, Result};
use crate::jellyfin::JellyfinClient;
use crate::playback;
use crate::state::{AppState, WidgetScope};
use crate::widgets;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::{info, warn};

const MAX_IPC_LINE_BYTES: usize = 65_536;
const IPC_READ_TIMEOUT_SECS: u64 = 5;

pub async fn serve_socket(
    path: &Path,
    client: JellyfinClient,
    state: Arc<AppState>,
    allow_other_uid: bool,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    #[cfg(unix)]
    let owner_uid = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = if allow_other_uid { 0o666 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        std::fs::metadata(path)?.uid()
    };
    info!(
        "ipc listening on {} (allow_other_uid={allow_other_uid})",
        path.display()
    );

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                warn!("ipc accept error: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
        };
        #[cfg(unix)]
        if !allow_other_uid {
            match stream.peer_cred() {
                Ok(cred) if cred.uid() == owner_uid || cred.uid() == 0 => {}
                Ok(cred) => {
                    warn!(
                        "ipc rejected unauthorized peer uid={} (owner={owner_uid})",
                        cred.uid()
                    );
                    continue;
                }
                Err(e) => {
                    warn!("ipc failed to read peer credentials: {e}");
                    continue;
                }
            }
        }
        let client = client.clone();
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, client, state).await {
                warn!("ipc client error: {e}");
            }
        });
    }
}

async fn handle_client(
    stream: UnixStream,
    client: JellyfinClient,
    state: Arc<AppState>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut limited = BufReader::new(reader.take((MAX_IPC_LINE_BYTES + 1) as u64));
    let mut buf = Vec::new();
    let read_res = tokio::time::timeout(
        std::time::Duration::from_secs(IPC_READ_TIMEOUT_SECS),
        limited.read_until(b'\n', &mut buf),
    )
    .await;
    let n = match read_res {
        Ok(res) => res?,
        Err(_) => {
            let _ = writer
                .write_all(b"{\"error\":\"ipc read timeout\"}\n")
                .await;
            return Err(JellyError::Other("ipc read timeout".into()));
        }
    };
    if n == 0 {
        return Ok(());
    }
    if buf.len() > MAX_IPC_LINE_BYTES {
        let _ = writer
            .write_all(b"{\"error\":\"ipc line exceeds 65536 bytes\"}\n")
            .await;
        return Err(JellyError::Other("ipc line exceeds 65536 bytes".into()));
    }
    let line = std::str::from_utf8(&buf)
        .map_err(|e| JellyError::Other(format!("invalid utf-8 in ipc line: {e}")))?
        .trim()
        .to_string();
    let response = dispatch(&line, &client, &state).await;
    let body = match response {
        Ok(v) => v.to_string(),
        Err(e) => json!({"error": e.to_string()}).to_string(),
    };
    writer.write_all(body.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    Ok(())
}

fn ensure_no_library_transition(state: &AppState, action: &str) -> Result<()> {
    if state.library_transition_pending() {
        return Err(JellyError::Other(format!(
            "library rebuild in progress; retry {action} after setup completes"
        )));
    }
    Ok(())
}

fn playback_account_allowed(client: &JellyfinClient, account_key: &str) -> bool {
    account_key.is_empty() || client.account_key_matches(account_key)
}

fn event_with_account_key(raw: &str, account_key: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    let Some(object) = value.as_object_mut() else {
        return raw.to_string();
    };
    object.insert(
        "account_key".to_string(),
        serde_json::Value::String(account_key.to_string()),
    );
    serde_json::to_string(&value).unwrap_or_else(|_| raw.to_string())
}

async fn current_library_server_id(state: &Arc<AppState>) -> Option<String> {
    current_library_server_id_checked(state).await.ok().flatten()
}

async fn current_library_server_id_checked(
    state: &Arc<AppState>,
) -> std::result::Result<Option<String>, String> {
    let Some(paths) = state.library_paths.read().await.clone() else {
        return Ok(None);
    };
    let map_path = paths.map_db_path;
    match tokio::task::spawn_blocking(move || {
        let _guard = crate::sync::schema::acquire_map_read_guard(&map_path)
            .map_err(|e| e.to_string())?;
        crate::sync::schema::MapDb::library_identity_strict(&map_path)
            .map(|identity| identity.map(|identity| identity.server_id))
            .map_err(|e| e.to_string())
    })
    .await
    {
        Ok(result) => result,
        Err(e) => Err(format!("map identity join failed: {e}")),
    }
}

async fn verified_endpoint_library_server_id(
    state: &Arc<AppState>,
    session_id: &str,
) -> Option<String> {
    let paths = state.library_paths.read().await.clone()?;
    let map_path = paths.map_db_path;
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        let _guard = crate::sync::schema::acquire_map_read_guard(&map_path).ok();
        let identity = crate::sync::schema::MapDb::library_identity(&map_path)
            .ok()
            .flatten()?;
        crate::sync::verify_endpoint_session_binding(
            &map_path,
            &identity.server_id,
            &session_id,
        )
        .then_some(identity.server_id)
    })
    .await
    .ok()
    .flatten()
}

pub async fn dispatch(
    line: &str,
    client: &JellyfinClient,
    state: &Arc<AppState>,
) -> Result<serde_json::Value> {
    if let Some(name) = line.strip_prefix("WIDGET ") {
        return Ok(widgets::widget_payload(state, name.trim()).await);
    }
    if let Some(term) = line.strip_prefix("SEARCH ") {
        ensure_no_library_transition(state, "search")?;
        let items = widgets::search_items(client, state, term.trim()).await?;
        return Ok(serde_json::to_value(items)?);
    }
    if line == "LIBRARIES" {
        ensure_no_library_transition(state, "libraries")?;
        let views = widgets::library_views(client).await?;
        return Ok(serde_json::to_value(views)?);
    }
    if let Some(args) = line.strip_prefix("BROWSE ") {
        ensure_no_library_transition(state, "browse")?;
        let items = widgets::browse_query(client, args.trim()).await?;
        return Ok(serde_json::to_value(items)?);
    }
    if let Some(rest) = line.strip_prefix("PLAY ") {
        ensure_no_library_transition(state, "playback")?;
        let mut parts = rest.split_whitespace();
        let id = parts.next().unwrap_or("");
        let source = match parts.next() {
            Some("-") | None => None,
            Some(source) => Some(source),
        };
        let account_key = parts.next().unwrap_or("");
        let admitted_key = client.account_key();
        if !playback_account_allowed(client, account_key) {
            info!(
                item_id = id,
                %account_key,
                expected = %client.account_key(),
                "ignoring stale playback request from superseded account"
            );
            return Err(JellyError::Other(
                "playback cancelled: account changed".into(),
            ));
        }
        let play = playback::resolve_play(client, Some(state), id, source).await?;
        if !client.account_key_matches(&admitted_key)
            || !playback_account_allowed(client, account_key)
        {
            info!(
                item_id = id,
                %account_key,
                expected = %client.account_key(),
                "discarding playback resolved under a superseded account"
            );
            return Err(JellyError::Other(
                "playback cancelled: account changed".into(),
            ));
        }
        if state.library_transition_pending() {
            info!(item_id = id, "discarding playback resolved during library transition");
            return Err(JellyError::Other(
                "playback cancelled: library transition in progress".into(),
            ));
        }
        let map_db_path = state
            .library_paths
            .read()
            .await
            .clone()
            .map(|paths| paths.map_db_path);
        let admission_server_id = match current_library_server_id(state).await {
            Some(server_id) => Some(server_id),
            None => client
                .public_server_info()
                .await
                .ok()
                .map(|info| info.id)
                .filter(|id| !id.is_empty()),
        };
        let state_for_record = Arc::clone(state);
        let session_id = play.play_session_id.clone();
        let key_for_record = admitted_key.clone();
        let map_db_path_for_read = map_db_path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let recorded_server = state_for_record.record_admitted_play_session_with_library(
                &session_id,
                &key_for_record,
                || {
                    let map_path = map_db_path_for_read?;
                    let _guard = crate::sync::schema::acquire_map_read_guard(&map_path).ok();
                    crate::sync::schema::MapDb::library_identity(&map_path)
                        .ok()
                        .flatten()
                        .map(|identity| identity.server_id)
                },
                admission_server_id.as_deref(),
            );
            if key_for_record.starts_with("endpoint:")
                && let (Some(server_id), Some(map_path)) =
                    (recorded_server, map_db_path.as_ref())
            {
                crate::sync::persist_endpoint_session_bindings(
                    map_path,
                    &server_id,
                    std::slice::from_ref(&session_id),
                );
            }
        })
        .await;
        return Ok(serde_json::to_value(play)?);
    }
    if let Some(raw) = line.strip_prefix("EVENT ") {
        return handle_event(raw, client, state).await;
    }
    if let Some(pid_str) = line.strip_prefix("HELLO ") {
        if let Ok(pid) = pid_str.trim().parse::<u64>() {
            state.register_kodi_pid(pid);
        }
        return Ok(json!({"ok": true}));
    }
    if line == "STATUS" {
        let snap = state.status_snapshot().await;
        let progress = state.sync_progress_snapshot();
        return Ok(json!({
            "online": snap.online,
            "syncing": snap.syncing,
            "last_error": snap.last_error,
            "last_full_sync": snap.last_full_sync,
            "library_items": snap.library_items,
            "library_gen": snap.library_gen,
            "widget_gen": snap.widget_gen,
            "library_upgrade_gen": snap.library_upgrade_gen,
            "library_upgrade_notice": snap.library_upgrade_notice,
            "library_upgrade_pending": snap.library_upgrade_pending,
            "needs_restart": snap.needs_restart,
            "sync_progress": {
                "pass": progress.pass,
                "written": progress.written,
                "total": progress.total,
            },
            "server": client.base_url(),
            "jellyfin_api": "12.x",
            "auth": client.auth_status(),
            "pid": std::process::id(),
            "instance_id": state.instance_id,
            "uptime_secs": state.uptime_secs(),
        }));
    }
    if line == "RESYNC" {
        let already_running = state.syncing.load(Ordering::SeqCst);
        let newly_queued = state.request_resync();
        return Ok(json!({
            "queued": true,
            "already_running": already_running,
            "already_pending": !newly_queued,
        }));
    }
    if let Some(rest) = line.strip_prefix("NEXT ") {
        ensure_no_library_transition(state, "next episode")?;
        let mut parts = rest.split_whitespace();
        let item_id = parts.next().unwrap_or("");
        let series_id = parts.next().unwrap_or("");
        let account_key = parts.next().unwrap_or("");
        if !account_key.is_empty() && !client.account_key_matches(account_key) {
            info!(
                item_id,
                %account_key,
                expected = %client.account_key(),
                "ignoring stale next-episode request from superseded account"
            );
            return Ok(json!({"id": null, "title": null, "ignored": "stale_account"}));
        }
        let next = client.adjacent_next_for_item(series_id, item_id).await?;
        return Ok(json!({
            "id": next.as_ref().map(|it| it.id.clone()),
            "title": next.as_ref().map(|it| it.name.clone()),
        }));
    }
    if let Some(id) = line.strip_prefix("PLAYED ") {
        ensure_no_library_transition(state, "played update")?;
        let item_id = id.trim();
        let admitted_key = client.account_key();
        // Acquire the canonical stop gate before the map guard to match the stop path's
        // lock order, revalidating the canonical ID under the map guard so a concurrent
        // publication cannot let PLAYED and a pending stop retry hold different gates.
        let (gate_key, play_gate, play_stop, canonical_id, aliases, map_path, _map_guard) =
            acquire_canonical_played_gate(state, item_id, 4).await?;
        let played_res: Result<()> = async {
            let played_epoch_before = state.userdata_epoch();
            // Recheck the transition fence and admitted account after waiting on the
            // gate and map guard so fenced/superseded PLAYED never mutates server state.
            ensure_no_library_transition(state, "played update")?;
            if !client.account_key_matches(&admitted_key) {
                return Err(crate::error::JellyError::Other(
                    "account changed during played update".into(),
                ));
            }
            client.mark_played(item_id).await?;
        // Re-read sibling aliases after mark_played and merge them into the initial set so
        // concurrent reconcile_siblings additions or removals during the HTTP request cannot
        // drop either old or newly merged IDs from the concurrency check and clear.
        let mut aliases = aliases;
        if let Some(path) = map_path {
            match refresh_userdata_aliases(path, item_id).await {
                Ok((refreshed_canon, refreshed_aliases)) => {
                    if refreshed_canon != canonical_id
                        && !aliases.iter().any(|a| a == &refreshed_canon)
                    {
                        aliases.push(refreshed_canon);
                    }
                    for alias in refreshed_aliases {
                        if alias != canonical_id && !aliases.iter().any(|a| a == &alias) {
                            aliases.push(alias);
                        }
                    }
                }
                Err(e) => {
                    warn!(item_id, "failed to refresh userdata aliases after PLAYED: {e}");
                }
            }
        }
        let _guard = state.userdata_lock.lock().await;
        if !state.library_transition_pending() && client.account_key_matches(&admitted_key) {
            let mut concurrent = state.is_local_userdata_in_flight(&canonical_id).await
                || state.userdata_begun_epoch(&canonical_id) > played_epoch_before
                || state.last_local_userdata_write_epoch(&canonical_id) > played_epoch_before;
            if !concurrent {
                for alias in &aliases {
                    if state.is_local_userdata_in_flight(alias).await
                        || state.userdata_begun_epoch(alias) > played_epoch_before
                        || state.last_local_userdata_write_epoch(alias) > played_epoch_before
                    {
                        concurrent = true;
                        break;
                    }
                }
            }
            if !concurrent {
                let cleared =
                    state.clear_unsent_local_userdata_with_aliases(&canonical_id, &aliases);
                // Invalidate any in-flight delta snapshot fetched before PLAYED succeeded.
                state
                    .userdata_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if cleared {
                    // Queue a targeted userdata refresh in case KodiSync already
                    // advanced its checkpoint past this watched update.
                    state.queue_userdata_refresh(&canonical_id);
                    state.mark_delta_pending();
                    state.delta_notify.notify_one();
                }
            }
        }
            Ok(())
        }
        .await;
        drop(play_stop);
        state.release_stop_gate(&gate_key, &play_gate).await;
        played_res?;
        return Ok(json!({"ok": true}));
    }
    if let Some(id) = line.strip_prefix("FAVORITE ") {
        ensure_no_library_transition(state, "favorite update")?;
        client.mark_favorite(id.trim()).await?;
        return Ok(json!({"ok": true}));
    }
    if line == "PRIME_WIDGETS" {
        // Startup priming may legitimately exceed the interactive socket budget.
        widgets::refresh_widgets_prime(client, state, WidgetScope::Full).await?;
        return Ok(json!({"ok": true}));
    }
    if line == "REFRESH_WIDGETS" {
        widgets::refresh_widgets_now(client, state, WidgetScope::Full).await?;
        return Ok(json!({"ok": true}));
    }
    Err(JellyError::Other(format!("unknown command: {line}")))
}

#[cfg(test)]
thread_local! {
    static FENCE_RACE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

/// Replay terminal playback events deferred while the library transition fence
/// was set. Events whose account key no longer matches the verified account
/// are dropped.
pub async fn replay_deferred_terminals(
    events: Vec<(String, String)>,
    client: &JellyfinClient,
    state: &Arc<AppState>,
) {
    for (account_key, raw) in events {
        if !client.account_key_matches(&account_key) {
            info!(
                %account_key,
                expected = %client.account_key(),
                "discarding deferred playback event after account change"
            );
            continue;
        }
        if let Err(e) = handle_event_inner(&raw, client, state, true).await {
            warn!("deferred playback event replay failed: {e}");
        }
    }
}

pub async fn handle_event(
    raw: &str,
    client: &JellyfinClient,
    state: &Arc<AppState>,
) -> Result<serde_json::Value> {
    handle_event_inner(raw, client, state, false).await
}

async fn handle_event_inner(
    raw: &str,
    client: &JellyfinClient,
    state: &Arc<AppState>,
    replay: bool,
) -> Result<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(raw)?;
    let event = v.get("event").and_then(|x| x.as_str()).unwrap_or("");
    let item_id = v
        .get("item_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let media_source_id = v
        .get("media_source_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let play_session_id = v
        .get("play_session_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let play_method = v
        .get("play_method")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("DirectPlay")
        .to_string();
    let pos = v.get("pos").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let duration = v.get("duration").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let failed = v.get("failed").and_then(|x| x.as_bool()).unwrap_or(false);
    let next_media_type = v
        .get("next_media_type")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let position_ticks = (pos * 10_000_000.0) as i64;
    let duration_ticks = (duration * 10_000_000.0) as i64;
    let mut account_key = v
        .get("account_key")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let admitted_provenance = state.admitted_session_provenance(&play_session_id);
    if account_key.is_empty()
        && let Some((admitted, _)) = &admitted_provenance
    {
        account_key = admitted.clone();
    }

    info!(
        "ipc event={event} item={item_id} psid={play_session_id} method={play_method} pos={pos:.1}s dur={duration:.1}s"
    );

    let terminal = matches!(event, "stopped" | "ended");
    let admitted_key = if account_key.is_empty() {
        client.account_key()
    } else {
        account_key.clone()
    };
    let (provenance_server_id, mut admitted_identity_bound) = match admitted_provenance {
        Some((_, server_id)) => (Some(server_id), true),
        None => match state.active_playback_server_id(&item_id, &play_session_id) {
            Some(server_id) => (Some(server_id), true),
            None => (None, false),
        },
    };
    let mut admitted_library_server_id = match provenance_server_id {
        Some(server_id) => server_id,
        None if admitted_identity_bound => None,
        None => current_library_server_id(state).await,
    };
    if admitted_key.starts_with("endpoint:")
        && (!admitted_identity_bound || admitted_library_server_id.is_none())
        && let Some(server_id) = verified_endpoint_library_server_id(state, &play_session_id).await
        && admitted_library_server_id
            .as_deref()
            .is_none_or(|current| current == server_id)
    {
        admitted_library_server_id = Some(server_id);
        admitted_identity_bound = true;
    }
    let stale_account =
        !account_key.is_empty() && !client.account_key_matches(&account_key);
    let endpoint_library_mismatch = if admitted_key.starts_with("endpoint:")
        && !account_key.is_empty()
    {
        match current_library_server_id_checked(state).await {
            Ok(Some(current)) => admitted_library_server_id.as_deref() != Some(current.as_str()),
            Ok(None) => false,
            Err(e) => {
                warn!("map identity read failed; rejecting endpoint event: {e}");
                true
            }
        }
    } else {
        false
    };
    let endpoint_unbound = endpoint_library_mismatch
        || (!admitted_identity_bound
            && !account_key.is_empty()
            && admitted_key.starts_with("endpoint:")
            && admitted_library_server_id.is_some());
    let transition_pending = state.library_transition_pending();
    let fenced = transition_pending
        || stale_account
        || (account_key.is_empty() && state.reject_untagged_playback());
    if fenced {
        #[cfg(test)]
        FENCE_RACE_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook();
            }
        });
        // A playback admitted before the fence may start while the fence is
        // pending; track and report it rather than discarding the session.
        let started_identity_matches = match state.transition_identity_server_id() {
            Some(pending) => {
                let (server_part, _) = account_key.rsplit_once('|').unwrap_or(("", ""));
                server_part == pending
            }
            None => true,
        };
        let started_during_fence = event == "started"
            && !stale_account
            && !endpoint_unbound
            && !account_key.is_empty()
            && client.account_key_matches(&account_key)
            && started_identity_matches;
        if !started_during_fence {
            // Allow a terminal event for a session we previously accepted to
            // clear the local idle gate, without reporting account-bound data.
            if terminal {
                state.end_fenced_playback(&item_id, &play_session_id);
                state.mark_playback_session_ended(&play_session_id);
            }
            if transition_pending
                && terminal
                && !stale_account
                && !account_key.is_empty()
                && state.defer_terminal_if_fenced(
                    &account_key,
                    &event_with_account_key(raw, &account_key),
                )
            {
                // A temporary identity fence may clear with the same account;
                // keep the terminal event for replay after verification.
                info!(event, item_id, "ignoring account-bound playback event during library transition");
                return Ok(json!({"ok": true, "ignored": "transition_pending"}));
            }
            if state.library_transition_pending() {
                info!(event, item_id, "ignoring account-bound playback event during library transition");
                return Ok(json!({"ok": true, "ignored": "transition_pending"}));
            }
            if stale_account {
                info!(
                    event,
                    item_id,
                    %account_key,
                    expected = %client.account_key(),
                    "ignoring stale playback event from superseded account"
                );
                return Ok(json!({"ok": true, "ignored": "stale_account"}));
            }
            if account_key.is_empty() && state.reject_untagged_playback() {
                info!(
                    event,
                    item_id,
                    "ignoring untagged playback event after an account/library transition"
                );
                return Ok(json!({"ok": true, "ignored": "untagged_account"}));
            }
            // The fence cleared concurrently; re-check the account identity
            // before accepting the event under the possibly changed server key.
            if !account_key.is_empty() && !client.account_key_matches(&account_key) {
                info!(
                    event,
                    item_id,
                    %account_key,
                    expected = %client.account_key(),
                    "ignoring stale playback event from superseded account"
                );
                return Ok(json!({"ok": true, "ignored": "stale_account"}));
            }
        }
    }

    match event {
        "started" => {
            if endpoint_unbound {
                info!(
                    event,
                    item_id,
                    %account_key,
                    "ignoring unbound endpoint playback start after transition"
                );
                return Ok(json!({"ok": true, "ignored": "endpoint_unbound"}));
            }
            if !account_key.is_empty() && !client.account_key_matches(&account_key) {
                info!(
                    event,
                    item_id,
                    %account_key,
                    expected = %client.account_key(),
                    "ignoring stale playback start from superseded account"
                );
                return Ok(json!({"ok": true, "ignored": "stale_account"}));
            }
            if !state.begin_playback_session_if_not_ended(
                &item_id,
                &play_session_id,
                admitted_library_server_id.as_deref(),
            ) {
                info!(
                    event,
                    item_id,
                    play_session_id,
                    "ignoring delayed start for already stopped session"
                );
                return Ok(json!({"ok": true, "ignored": "already_stopped"}));
            }
            if !item_id.is_empty()
                && let Err(e) = client
                    .reporting_started(
                        &item_id,
                        &media_source_id,
                        &play_session_id,
                        position_ticks,
                        &play_method,
                    )
                    .await
            {
                warn!("reporting_started failed for {item_id}: {e}");
            }
        }
        "paused" | "progress" => {
            if endpoint_unbound {
                info!(
                    event,
                    item_id,
                    %account_key,
                    "ignoring unbound endpoint playback event after transition"
                );
                return Ok(json!({"ok": true, "ignored": "endpoint_unbound"}));
            }
            let paused = event == "paused";
            if !item_id.is_empty()
                && let Err(e) = client
                    .reporting_progress(
                        &item_id,
                        &media_source_id,
                        &play_session_id,
                        position_ticks,
                        duration_ticks,
                        paused,
                        &play_method,
                    )
                    .await
            {
                warn!("reporting_progress failed for {item_id}: {e}");
            }
        }
        "stopped" | "ended" => {
            state.mark_playback_session_ended(&play_session_id);
            if !replay {
                state.end_playback_session(&item_id, &play_session_id);
            }
            if !item_id.is_empty() {
                // 1. Instant optimistic in-memory update (<0.1ms) - Plezy/Findroid architecture.
                // A stop from a session that a newer `started` superseded must not
                // take over the widget cache.
                if !endpoint_unbound && state.stop_is_current(&item_id, &play_session_id) {
                    state.optimistic_update_cw(&item_id, pos, duration).await;
                }

                // 2. Background authoritative reporting and widget refresh
                let c = client.clone();
                let s = Arc::clone(state);
                let iid = item_id.clone();
                let msid = media_source_id.clone();
                let psid = play_session_id.clone();
                let pm = play_method.clone();
                let nmt = next_media_type.clone();
                let account_key_for_task = account_key.clone();
                let raw_event = event_with_account_key(raw, &admitted_key);
                // Register before returning the EVENT reply: a widget re-read
                // triggered by that reply then waits for the fast-path publish.
                let stop_guard = crate::state::AppState::begin_stop_refresh(state);
                let mut gate_key = resolve_canonical_gate_key(&s, &iid).await;
                let mut gate = s.stop_gate(&gate_key).await;
                tokio::spawn(async move {
                    let mut _stop = gate.lock().await;
                    s.begin_local_userdata(&iid).await;
                    // Hold the shared map guard across reporting and the local
                    // write so publication waits for admitted stop writes.
                    let mut guard_error = false;
                    let mut _map_guard = None;
                    let mut guarded_map_path = None;
                    let mut guarded_identity = None;
                    let mut gate_retries = 0u32;
                    for attempt in 0..5u32 {
                        if attempt > 0 {
                            let delay_ms = 50u64 << (attempt - 1);
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        }
                        let guard_map_path =
                            s.library_paths.read().await.clone().map(|p| p.map_db_path);
                        guarded_map_path = guard_map_path.clone();
                        guard_error = false;
                        _map_guard = match guard_map_path {
                            Some(path) => {
                                match tokio::task::spawn_blocking(move || {
                                    crate::sync::schema::acquire_map_read_guard(&path)
                                })
                                .await
                                {
                                    Ok(Ok(guard)) => Some(guard),
                                    Ok(Err(e)) => {
                                        warn!(attempt, "map read guard: {e}");
                                        guard_error = true;
                                        None
                                    }
                                    Err(e) => {
                                        warn!(attempt, "map read guard join: {e}");
                                        guard_error = true;
                                        None
                                    }
                                }
                            }
                            None => None,
                        };
                        guarded_identity = if guard_error {
                            None
                        } else {
                            match guarded_map_path.clone() {
                                Some(path) => match tokio::task::spawn_blocking(move || {
                                    crate::sync::schema::MapDb::library_identity(&path)
                                })
                                .await
                                {
                                    Ok(Ok(identity)) => identity,
                                    Ok(Err(e)) => {
                                        warn!(attempt, "map identity read failed: {e}");
                                        guard_error = true;
                                        None
                                    }
                                    Err(e) => {
                                        warn!(attempt, "map identity read join: {e}");
                                        guard_error = true;
                                        None
                                    }
                                },
                                None => None,
                            }
                        };
                        if !guard_error {
                            // Revalidate the canonical gate key under the map guard without
                            // acquiring a second gate while holding the map guard. Fail closed
                            // if the key keeps changing or changes on the final attempt.
                            if let Some(path) = guarded_map_path.clone() {
                                let item_owned = iid.clone();
                                let resolved = match tokio::task::spawn_blocking(move || {
                                    read_userdata_aliases(&path, &item_owned)
                                        .map(|(canon, _)| canon)
                                })
                                .await
                                {
                                    Ok(Ok(canon)) => canon,
                                    Ok(Err(e)) => {
                                        warn!(attempt, "stop canonical gate revalidation failed: {e}");
                                        guard_error = true;
                                        drop(_map_guard.take());
                                        continue;
                                    }
                                    Err(e) => {
                                        warn!(attempt, "stop canonical gate revalidation join failed: {e}");
                                        guard_error = true;
                                        drop(_map_guard.take());
                                        continue;
                                    }
                                };
                                if resolved != gate_key {
                                    drop(_map_guard.take());
                                    if gate_retries < 4 && attempt < 4 {
                                        drop(_stop);
                                        s.release_stop_gate(&gate_key, &gate).await;
                                        gate_key = resolved;
                                        gate = s.stop_gate(&gate_key).await;
                                        _stop = gate.lock().await;
                                        gate_retries += 1;
                                        continue;
                                    }
                                    guard_error = true;
                                    break;
                                }
                            }
                            break;
                        }
                        drop(_map_guard.take());
                    }
                    let (mut task_server_id, mut task_bound) =
                        match s.admitted_session_provenance(&psid) {
                            Some((_, server_id)) => (server_id, true),
                            None => match s.active_playback_server_id(&iid, &psid) {
                                Some(server_id) => (server_id, true),
                                None => (
                                    admitted_library_server_id.clone(),
                                    admitted_identity_bound,
                                ),
                            },
                        };
                    if !guard_error
                        && admitted_key.starts_with("endpoint:")
                        && (!task_bound || task_server_id.is_none())
                        && let Some(identity) = guarded_identity.as_ref()
                        && let Some(path) = guarded_map_path.as_ref()
                        && crate::sync::verify_endpoint_session_binding(
                            path,
                            &identity.server_id,
                            &psid,
                        )
                        && task_server_id
                            .as_deref()
                            .is_none_or(|current| current == identity.server_id)
                    {
                        task_server_id = Some(identity.server_id.clone());
                        task_bound = true;
                    }
                    let endpoint_unbound = !task_bound
                        && !account_key_for_task.is_empty()
                        && admitted_key.starts_with("endpoint:");
                    let identity_ok = !guard_error
                        && !endpoint_unbound
                        && stop_identity_matches_opt(
                            guarded_identity.as_ref(),
                            &admitted_key,
                            task_server_id.as_deref(),
                        );
                    let defer_for_retry = (identity_ok || guard_error)
                        && s.library_transition_pending()
                        && {
                            if s.admitted_session_provenance(&psid).is_none() {
                                s.record_admitted_play_session(
                                    &psid,
                                    &admitted_key,
                                    task_server_id.as_deref(),
                                );
                            }
                            s.defer_terminal_if_fenced(&admitted_key, &raw_event)
                        };
                    if !identity_ok || defer_for_retry {
                        if defer_for_retry {
                            warn!(
                                item = %iid,
                                guard_error,
                                "deferring stop report during library transition"
                            );
                        } else if guard_error {
                            warn!(
                                item = %iid,
                                "skipping stop report after retries: map identity read failed"
                            );
                        } else {
                            warn!(
                                item = %iid,
                                "skipping stop report: library identity changed"
                            );
                        }
                        let _guard = s.userdata_lock.lock().await;
                        s.end_local_userdata_locked(&iid).await;
                        drop(_stop);
                        s.release_stop_gate(&gate_key, &gate).await;
                        return;
                    }
                    let stopped_ok = match c
                        .reporting_stopped(
                            &iid,
                            &msid,
                            &psid,
                            position_ticks,
                            duration_ticks,
                            &pm,
                            failed,
                            &nmt,
                        )
                        .await
                    {
                        Ok(()) => {
                            info!(
                                "reporting_stopped confirmed for {iid} psid={psid} at {position_ticks} ticks ({pos:.1}s)"
                            );
                            true
                        }
                        Err(e) => {
                            warn!("reporting_stopped failed for {iid}: {e}");
                            false
                        }
                    };
                    let tracked_transcode = s.take_transcode_session(&psid);
                    if pm == "Transcode" && tracked_transcode {
                        let cc = c.clone();
                        let log_id = iid.clone();
                        let psid_for_stop = psid.clone();
                        tokio::spawn(async move {
                            if let Err(e) = cc.stop_transcode(&psid_for_stop).await {
                                warn!("stop_transcode failed for {log_id} psid={psid_for_stop}: {e}");
                            }
                        });
                    }
                    // Generic Next Up must not wait for the detail fetch.
                    if stopped_ok {
                        let fc = c.clone();
                        let fs = Arc::clone(&s);
                        let log_id = iid.clone();
                        let _fast = tokio::spawn(async move {
                            if let Err(e) =
                                widgets::refresh_stop_critical(&fc, &fs, None, Some(stop_guard))
                                    .await
                            {
                                warn!("widget fast-path failed for {log_id}: {e}");
                            }
                        });
                    } else {
                        drop(stop_guard);
                    }
                    let fetched_item = if stopped_ok {
                        c.get_item(&iid).await.ok()
                    } else {
                        None
                    };
                    let item_type = fetched_item.as_ref().map(|it| it.item_type.clone());
                    // Typed progress depends on the item type, so it starts after
                    // the detail fetch; the generic widgets are already published.
                    if stopped_ok {
                        let fc = c.clone();
                        let fs = Arc::clone(&s);
                        let log_id = iid.clone();
                        let _typed = tokio::spawn(async move {
                            if let Err(e) =
                                widgets::refresh_stop_typed(&fc, &fs, item_type.as_deref()).await
                            {
                                warn!("typed widget fast-path failed for {log_id}: {e}");
                            }
                        });
                    }
                    let needs_delta_retry = stopped_ok && fetched_item.is_none();
                    {
                        let _guard = s.userdata_lock.lock().await;
                        if endpoint_unbound
                            || s.library_transition_pending()
                            || !c.account_key_matches(&admitted_key)
                        {
                            warn!(
                                item = %iid,
                                "skipping local stop write during transition or superseded account"
                            );
                        } else if let Some(paths) = s.library_paths.read().await.clone() {
                            let result = apply_stop_local_update(StopLocalUpdate {
                                kodi_db_dir: &paths.kodi_db_dir,
                                map_db_path: &paths.map_db_path,
                                item_id: &iid,
                                pos,
                                duration,
                                stopped_ok,
                                fetched_item,
                                admitted_account_key: &admitted_key,
                                admitted_library_server_id: task_server_id.as_deref(),
                            })
                            .await;
                            if result.applied {
                                let write_epoch = s.record_local_userdata_write_with_aliases(
                                    &result.canonical_id,
                                    &result.aliases,
                                    stopped_ok,
                                );
                                if !stopped_ok {
                                    s.record_pending_stopped_report(
                                        &result.canonical_id,
                                        crate::state::PendingStoppedReport {
                                            item_id: iid.clone(),
                                            media_source_id: msid.clone(),
                                            play_session_id: psid.clone(),
                                            position_ticks,
                                            duration_ticks,
                                            play_method: pm.clone(),
                                            failed,
                                            next_media_type: nmt.clone(),
                                            account_key: admitted_key.clone(),
                                            write_epoch,
                                        },
                                    );
                                }
                            } else if stopped_ok && result.identity_valid {
                                // Acknowledge the confirmed stop without recording a
                                // skipped database mutation as a local write.
                                s.clear_unsent_local_userdata_with_aliases(
                                    &result.canonical_id,
                                    &result.aliases,
                                );
                            }
                        }
                        s.end_local_userdata_locked(&iid).await;
                    }
                    drop(_map_guard);
                    drop(_stop);
                    s.release_stop_gate(&gate_key, &gate).await;
                    if needs_delta_retry {
                        s.delta_notify.notify_one();
                    }
                    // Everything else (latest, favorites, random, ...) rebuilds
                    // once, coalesced with any delta/WebSocket-driven request.
                    widgets::request_widget_refresh(&c, &s, WidgetScope::UserData).await;
                });
            }
        }
        _ => {}
    }
    Ok(json!({"ok": true}))
}

fn stop_identity_matches_opt(
    identity: Option<&crate::sync::schema::LibraryIdentity>,
    admitted_account_key: &str,
    admitted_library_server_id: Option<&str>,
) -> bool {
    if admitted_account_key.is_empty() {
        return true;
    }
    match identity {
        Some(identity) => {
            stop_identity_matches(identity, admitted_account_key, admitted_library_server_id)
        }
        None => {
            !(admitted_account_key
                .rsplit_once('|')
                .is_some_and(|(id, _)| id.starts_with("endpoint:"))
                && admitted_library_server_id.is_some())
        }
    }
}

fn stop_identity_matches(
    identity: &crate::sync::schema::LibraryIdentity,
    admitted_account_key: &str,
    admitted_library_server_id: Option<&str>,
) -> bool {
    let (identity_part, user_part) = admitted_account_key
        .rsplit_once('|')
        .unwrap_or(("", ""));
    let user_matches = crate::auth::normalize_user_id(&identity.user_id)
        == crate::auth::normalize_user_id(user_part);
    if identity_part.starts_with("endpoint:") {
        user_matches && admitted_library_server_id == Some(identity.server_id.as_str())
    } else {
        user_matches && identity_part == identity.server_id
    }
}

pub struct StopLocalUpdate<'a> {
    pub kodi_db_dir: &'a Path,
    pub map_db_path: &'a Path,
    pub item_id: &'a str,
    pub pos: f64,
    pub duration: f64,
    pub stopped_ok: bool,
    pub fetched_item: Option<crate::jellyfin::types::JellyfinItem>,
    pub admitted_account_key: &'a str,
    pub admitted_library_server_id: Option<&'a str>,
}

fn read_userdata_aliases(map_path: &Path, item_id: &str) -> Result<(String, Vec<String>)> {
    let mut aliases = vec![item_id.to_string()];
    let canon = match crate::sync::schema::canonical_mapped_id(map_path, item_id) {
        Ok(Some(canon)) => canon,
        Ok(None) => item_id.to_string(),
        Err(crate::error::JellyError::Sqlite(rusqlite::Error::SqliteFailure(_, Some(ref msg))))
            if msg.contains("no such table: map") =>
        {
            item_id.to_string()
        }
        Err(e) => return Err(e),
    };
    let extra = crate::sync::schema::MapDb::sibling_ids(map_path, &canon)?;
    aliases.extend(extra);
    Ok((canon, aliases))
}

async fn acquire_canonical_played_gate(
    state: &Arc<AppState>,
    item_id: &str,
    max_retries: u32,
) -> Result<(
    String,
    Arc<tokio::sync::Mutex<()>>,
    tokio::sync::OwnedMutexGuard<()>,
    String,
    Vec<String>,
    Option<std::path::PathBuf>,
    Option<std::fs::File>,
)> {
    acquire_canonical_played_gate_with_hook(state, item_id, max_retries, None).await
}

async fn acquire_canonical_played_gate_with_hook(
    state: &Arc<AppState>,
    item_id: &str,
    max_retries: u32,
    mut after_initial_lookup: Option<&tokio::sync::Barrier>,
) -> Result<(
    String,
    Arc<tokio::sync::Mutex<()>>,
    tokio::sync::OwnedMutexGuard<()>,
    String,
    Vec<String>,
    Option<std::path::PathBuf>,
    Option<std::fs::File>,
)> {
    let mut gate_key = resolve_canonical_gate_key(state, item_id).await;
    if let Some(barrier) = after_initial_lookup.take() {
        barrier.wait().await;
    }
    let mut retries = 0u32;
    loop {
        let gate = state.stop_gate(&gate_key).await;
        let play_stop = Arc::clone(&gate).lock_owned().await;
        let (canonical_id, aliases, map_path, map_guard) =
            match resolve_userdata_aliases(state, item_id).await {
                Ok(v) => v,
                Err(e) => {
                    drop(play_stop);
                    state.release_stop_gate(&gate_key, &gate).await;
                    return Err(e);
                }
            };
        if canonical_id != gate_key {
            drop(map_guard);
            drop(play_stop);
            state.release_stop_gate(&gate_key, &gate).await;
            if retries >= max_retries {
                return Err(crate::error::JellyError::Deferred(
                    "item mapping changed during played update".into(),
                ));
            }
            gate_key = canonical_id;
            retries += 1;
            continue;
        }
        return Ok((
            gate_key,
            gate,
            play_stop,
            canonical_id,
            aliases,
            map_path,
            map_guard,
        ));
    }
}

async fn resolve_canonical_gate_key(state: &Arc<AppState>, item_id: &str) -> String {
    let Some(paths) = state.library_paths.read().await.clone() else {
        return item_id.to_string();
    };
    let map_path = paths.map_db_path;
    let item_owned = item_id.to_string();
    tokio::task::spawn_blocking(move || {
        read_userdata_aliases(&map_path, &item_owned)
            .map(|(canon, _)| canon)
            .unwrap_or(item_owned)
    })
    .await
    .unwrap_or_else(|_| item_id.to_string())
}

async fn refresh_userdata_aliases(
    map_path: std::path::PathBuf,
    item_id: &str,
) -> Result<(String, Vec<String>)> {
    let item_owned = item_id.to_string();
    tokio::task::spawn_blocking(move || read_userdata_aliases(&map_path, &item_owned))
        .await
        .map_err(|e| {
            crate::error::JellyError::Other(format!("userdata alias lookup task failed: {e}"))
        })?
}

async fn resolve_userdata_aliases(
    state: &Arc<AppState>,
    item_id: &str,
) -> Result<(
    String,
    Vec<String>,
    Option<std::path::PathBuf>,
    Option<std::fs::File>,
)> {
    let Some(paths) = state.library_paths.read().await.clone() else {
        return Ok((item_id.to_string(), vec![item_id.to_string()], None, None));
    };
    let map_path = paths.map_db_path;
    let map_path_for_task = map_path.clone();
    let item_owned = item_id.to_string();
    let ((canon, aliases), map_guard) =
        tokio::task::spawn_blocking(move || -> Result<_> {
            let map_guard = crate::sync::schema::acquire_map_read_guard(&map_path_for_task)?;
            let resolved = read_userdata_aliases(&map_path_for_task, &item_owned)?;
            Ok((resolved, map_guard))
        })
        .await
        .map_err(|e| {
            crate::error::JellyError::Other(format!("userdata alias lookup task failed: {e}"))
        })??;
    Ok((canon, aliases, Some(map_path), Some(map_guard)))
}

#[derive(Debug, Clone)]
pub struct StopLocalUpdateResult {
    pub applied: bool,
    pub identity_valid: bool,
    pub canonical_id: String,
    pub aliases: Vec<String>,
}

impl StopLocalUpdateResult {
    fn skipped(item_id: String, identity_valid: bool) -> Self {
        Self {
            applied: false,
            identity_valid,
            canonical_id: item_id,
            aliases: Vec::new(),
        }
    }
}

pub async fn apply_stop_local_update(update: StopLocalUpdate<'_>) -> StopLocalUpdateResult {
    let StopLocalUpdate {
        kodi_db_dir,
        map_db_path,
        item_id,
        pos,
        duration,
        stopped_ok,
        fetched_item,
        admitted_account_key,
        admitted_library_server_id,
    } = update;
    let db_dir = kodi_db_dir.to_path_buf();
    let map_path = map_db_path.to_path_buf();
    let iid_db = item_id.to_string();
    let fallback_id = iid_db.clone();
    let admitted_account_key = admitted_account_key.to_string();
    let admitted_library_server_id = admitted_library_server_id.map(str::to_string);
    tokio::task::spawn_blocking(move || -> StopLocalUpdateResult {
        let _map_guard = match crate::sync::schema::acquire_map_read_guard(&map_path) {
            Ok(guard) => guard,
            Err(e) => {
                warn!("map read guard: {e}");
                return StopLocalUpdateResult::skipped(iid_db, false);
            }
        };
        let journal_path = crate::sync::publication_journal_path(&map_path);
        match journal_path.try_exists() {
            Ok(true) | Err(_) => {
                warn!(
                    item = %iid_db,
                    "skipping local stop write while publication recovery is pending"
                );
                return StopLocalUpdateResult::skipped(iid_db, false);
            }
            Ok(false) => {}
        }
        if !admitted_account_key.is_empty() {
            match crate::sync::schema::MapDb::library_identity(&map_path) {
                Ok(Some(identity)) => {
                    if !stop_identity_matches(
                        &identity,
                        &admitted_account_key,
                        admitted_library_server_id.as_deref(),
                    ) {
                        warn!(
                            item = %iid_db,
                            admitted = %admitted_account_key,
                            stored = %identity.server_id,
                            "skipping local stop write: library identity changed"
                        );
                        return StopLocalUpdateResult::skipped(iid_db, false);
                    }
                }
                Ok(None) => {
                    if admitted_account_key
                        .rsplit_once('|')
                        .is_some_and(|(id, _)| id.starts_with("endpoint:"))
                        && admitted_library_server_id.is_some()
                    {
                        warn!(
                            item = %iid_db,
                            "skipping local stop write: library identity was removed"
                        );
                        return StopLocalUpdateResult::skipped(iid_db, false);
                    }
                }
                Err(e) => {
                    warn!("map identity check failed; skipping local stop write: {e}");
                    return StopLocalUpdateResult::skipped(iid_db, false);
                }
            }
        }
        let videos = match crate::sync::find_or_create_myvideos_path(&db_dir) {
            Ok(p) => p,
            Err(e) => {
                warn!("myvideos path: {e}");
                return StopLocalUpdateResult::skipped(iid_db, true);
            }
        };
        let mut aliases = vec![iid_db.clone()];
        let target_id = if crate::sync::schema::MapDb::lookup(&map_path, &iid_db)
            .ok()
            .flatten()
            .is_some()
        {
            iid_db.clone()
        } else if let Some(ref item) = fetched_item {
            let sibs = crate::jellyfin::sibling_version_ids(&iid_db, Some(item), &[]);
            aliases.extend(sibs.iter().cloned());
            sibs.into_iter()
                .find(|sib| {
                    crate::sync::schema::MapDb::lookup(&map_path, sib)
                        .ok()
                        .flatten()
                        .is_some()
                })
                .unwrap_or_else(|| iid_db.clone())
        } else {
            iid_db.clone()
        };
        let res = if let Some(ref item) = fetched_item
            && item.user_data.is_some()
        {
            crate::sync::schema::apply_item_userdata_checked(&videos, &map_path, &target_id, item)
        } else if stopped_ok {
            crate::sync::schema::apply_playback_without_increment(
                &videos, &map_path, &target_id, pos, duration,
            )
        } else {
            crate::sync::schema::apply_playback(&videos, &map_path, &target_id, pos, duration)
        };
        let canonical_id = crate::sync::schema::canonical_mapped_id(&map_path, &target_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| target_id.clone());
        if canonical_id != target_id {
            aliases.push(target_id);
        }
        if let Ok(sibs) = crate::sync::schema::MapDb::sibling_ids(&map_path, &canonical_id) {
            aliases.extend(sibs);
        }
        match res {
            Ok(applied) => StopLocalUpdateResult {
                applied,
                identity_valid: true,
                canonical_id,
                aliases,
            },
            Err(e) => {
                warn!("local playback update failed: {e}");
                StopLocalUpdateResult {
                    applied: false,
                    identity_valid: true,
                    canonical_id,
                    aliases,
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| StopLocalUpdateResult::skipped(fallback_id, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    type GatedPlaybackServer = (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    );

    async fn spawn_gated_playback_server(include_session: bool) -> GatedPlaybackServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let seen = Arc::new(tokio::sync::Mutex::new(Some(seen_tx)));
        let release = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_paths = Arc::clone(&paths);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen);
                let release = Arc::clone(&release);
                let server_paths = Arc::clone(&server_paths);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let header_end = buf
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .unwrap_or(buf.len())
                        + 4;
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            if key.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let line = req.lines().next().unwrap_or("");
                    let path = line.split_whitespace().nth(1).unwrap_or("");
                    server_paths
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(path.to_string());
                    let body = if path.contains("/PlaybackInfo") {
                        if let Some(tx) = seen.lock().await.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release.lock().await.take() {
                            let _ = rx.await;
                        }
                        if include_session {
                            r#"{"MediaSources":[{"Id":"ms-1","Name":"1080p","SupportsDirectPlay":true,"MediaStreams":[{"Type":"Video","Width":1920,"Height":1080}]}],"PlaySessionId":"ps-1"}"#.to_string()
                        } else {
                            r#"{"MediaSources":[{"Id":"ms-1","Name":"1080p","SupportsDirectPlay":true,"MediaStreams":[{"Type":"Video","Width":1920,"Height":1080}]}]}"#.to_string()
                        }
                    } else if path.contains("/Users/u1/Items/play-item") {
                        r#"{"Id":"play-item","Name":"Movie","Type":"Movie","RunTimeTicks":100000000}"#.to_string()
                    } else {
                        "{}".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), seen_rx, release_tx, server, paths)
    }

    fn playback_client(base: &str) -> JellyfinClient {
        JellyfinClient::new(&Config {
            server_url: base.to_string(),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn play_rejects_identity_change_during_resolution() {
        let (base, seen_rx, release_tx, server, _paths) = spawn_gated_playback_server(true).await;
        let client = playback_client(&base);
        let old_key = client.account_key();
        assert!(old_key.starts_with("endpoint:"));
        client.adopt_server_identity("srv-a");
        let state = AppState::new();
        let dispatch_task = tokio::spawn({
            let client = client.clone();
            let state = Arc::clone(&state);
            let line = format!("PLAY play-item - {old_key}");
            async move { dispatch(&line, &client, &state).await }
        });
        seen_rx.await.unwrap();
        client.adopt_server_identity("srv-b");
        let _ = release_tx.send(());
        let err = dispatch_task
            .await
            .unwrap()
            .expect_err("stale playback must be rejected after resolution");
        assert!(err.to_string().contains("account changed"), "{err}");
        server.abort();
    }

    #[tokio::test]
    async fn play_rejects_untagged_identity_change_during_resolution() {
        let (base, seen_rx, release_tx, server, _paths) = spawn_gated_playback_server(true).await;
        let client = playback_client(&base);
        client.adopt_server_identity("srv-a");
        let state = AppState::new();
        let dispatch_task = tokio::spawn({
            let client = client.clone();
            let state = Arc::clone(&state);
            async move { dispatch("PLAY play-item", &client, &state).await }
        });
        seen_rx.await.unwrap();
        client.adopt_server_identity("srv-b");
        let _ = release_tx.send(());
        let err = dispatch_task
            .await
            .unwrap()
            .expect_err("untagged playback must be rejected after identity change");
        assert!(err.to_string().contains("account changed"), "{err}");
        server.abort();
    }

    #[tokio::test]
    async fn play_rejects_when_transition_fence_set_during_resolution() {
        let (base, seen_rx, release_tx, server, _paths) = spawn_gated_playback_server(true).await;
        let client = playback_client(&base);
        let state = AppState::new();
        let dispatch_task = tokio::spawn({
            let client = client.clone();
            let state = Arc::clone(&state);
            async move { dispatch("PLAY play-item", &client, &state).await }
        });
        seen_rx.await.unwrap();
        state.set_library_transition_pending(true);
        let _ = release_tx.send(());
        let err = dispatch_task
            .await
            .unwrap()
            .expect_err("playback must fail when the fence is set during resolution");
        assert!(err.to_string().contains("library transition"), "{err}");
        server.abort();
    }

    #[tokio::test]
    async fn play_records_admission_without_play_session_id() {
        let (base, seen_rx, release_tx, server, _paths) = spawn_gated_playback_server(false).await;
        let client = playback_client(&base);
        let state = AppState::new();
        let dispatch_task = tokio::spawn({
            let client = client.clone();
            let state = Arc::clone(&state);
            async move { dispatch("PLAY play-item", &client, &state).await }
        });
        seen_rx.await.unwrap();
        let _ = release_tx.send(());
        let play = dispatch_task.await.unwrap().unwrap();
        let session_id = play["play_session_id"].as_str().unwrap();
        assert!(
            session_id.starts_with("local-"),
            "missing PlaySessionId must get a local session id: {play}"
        );
        let (key, server_id) = state
            .admitted_session_provenance(session_id)
            .expect("admission recorded under generated session id");
        assert_eq!(key, client.account_key());
        assert_eq!(server_id, None);
        server.abort();
    }

    #[test]
    fn stop_identity_matches_requires_same_library_identity() {
        let identity = crate::sync::schema::LibraryIdentity {
            server_id: "new-srv".into(),
            user_id: "u1".into(),
            server_url: "https://jf.test".into(),
        };
        assert!(stop_identity_matches(&identity, "new-srv|u1", None));
        assert!(!stop_identity_matches(&identity, "old-srv|u1", None));
        assert!(!stop_identity_matches(&identity, "new-srv|u2", None));
        assert!(!stop_identity_matches(
            &identity,
            "endpoint:http://jf.test|u1",
            None
        ));
        assert!(!stop_identity_matches(
            &identity,
            "endpoint:http://jf.test|u1",
            Some("old-srv")
        ));
        assert!(stop_identity_matches(
            &identity,
            "endpoint:http://jf.test|u1",
            Some("new-srv")
        ));
    }

    #[test]
    fn playback_account_recheck_rejects_identity_change_during_request() {
        let base = Config {
            access_token: "tok".into(),
            user_id: "u1".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&base).unwrap();
        let old_key = client.account_key();
        assert!(old_key.starts_with("endpoint:"));
        client.adopt_server_identity("srv-a");
        assert!(
            playback_account_allowed(&client, &old_key),
            "endpoint alias is allowed before the identity change"
        );
        client.adopt_server_identity("srv-b");
        assert!(
            !playback_account_allowed(&client, &old_key),
            "alias cleared during the request must be rejected after resolution"
        );
    }

    #[tokio::test]
    async fn play_records_identity_resolved_during_session_binding() {
        let (base, seen_rx, release_tx, server, paths) = spawn_gated_playback_server(true).await;
        let client = playback_client(&base);
        let old_key = client.account_key();
        assert!(old_key.starts_with("endpoint:"));
        let state = Arc::new(AppState::new());
        let temp = tempfile::tempdir().unwrap();
        let map_path = temp.path().join("map.db");
        crate::sync::schema::MapDb::set_meta(&map_path, "server_url", "http://jf.test").unwrap();
        *state.library_paths.write().await = Some(crate::state::LibraryPaths {
            kodi_db_dir: temp.path().to_path_buf(),
            map_db_path: map_path.clone(),
        });
        let dispatch_task = tokio::spawn({
            let client = client.clone();
            let state = Arc::clone(&state);
            let line = format!("PLAY play-item - {old_key}");
            async move { dispatch(&line, &client, &state).await }
        });
        seen_rx.await.unwrap();
        crate::sync::schema::MapDb::set_library_identity(
            &map_path,
            &crate::sync::schema::LibraryIdentity {
                server_id: "srv-map".into(),
                user_id: "u1".into(),
                server_url: "http://jf.test".into(),
            },
        )
        .unwrap();
        client.adopt_server_identity("srv-map");
        state.bind_unbound_playback_provenance("srv-map");
        let _ = release_tx.send(());
        dispatch_task.await.unwrap().unwrap();
        assert_eq!(
            state.admitted_session_provenance("ps-1"),
            Some((old_key.clone(), Some("srv-map".into())))
        );
        let stop = format!(
            "EVENT {{\"event\":\"stopped\",\"item_id\":\"play-item\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{old_key}\"}}"
        );
        dispatch(&stop, &client, &state).await.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline
            && !paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains("/Sessions/Playing/Stopped"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains("/Sessions/Playing/Stopped")),
            "bound stop must report: {:?}",
            paths.lock().unwrap()
        );
        server.abort();
    }

    #[tokio::test]
    async fn binding_between_identity_read_and_session_record_is_serialized() {
        let state = Arc::new(AppState::new());
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let recorder = {
            let state = Arc::clone(&state);
            tokio::task::spawn_blocking(move || {
                state.record_admitted_play_session_with_library(
                    "ps-race",
                    "endpoint:http://jf.test|u1",
                    || {
                        let _ = read_tx.send(());
                        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
                        None
                    },
                    Some("srv-map"),
                );
            })
        };
        read_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let binder = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || state.bind_unbound_playback_provenance("srv-map"))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        release_tx.send(()).unwrap();
        recorder.await.unwrap();
        binder.join().unwrap();
        assert_eq!(
            state.admitted_session_provenance("ps-race"),
            Some((
                "endpoint:http://jf.test|u1".into(),
                Some("srv-map".into())
            ))
        );
    }

    #[tokio::test]
    async fn fence_clear_race_rechecks_account_before_accepting_event() {
        let mock = crate::testutil::spawn_mock();
        let cfg = Config {
            server_url: mock.base.clone(),
            server_id: Some("old-srv".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        let old_key = client.account_key();
        state.begin_playback("list-movie", "ps-1");
        state.set_playing(true);
        state.set_library_transition_pending(true);
        let hook_client = client.clone();
        let hook_state = std::sync::Arc::clone(&state);
        FENCE_RACE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                hook_client.adopt_server_identity("new-srv");
                hook_state.set_library_transition_pending(false);
            }));
        });
        let line = format!(
            "{{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{old_key}\"}}"
        );
        let reply = handle_event(&line, &client, &state).await.unwrap();
        assert_eq!(reply["ignored"], "stale_account");
        assert!(state.take_deferred_terminals().is_empty());
        assert!(mock.paths().is_empty());
    }

    #[tokio::test]
    async fn status_reports_pid_and_monotonic_uptime() {
        let cfg = Config {
            server_url: "https://example.test".into(),
            user_id: "u".into(),
            access_token: "t".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();

        let first = dispatch("STATUS", &client, &state).await.unwrap();
        let second = dispatch("STATUS", &client, &state).await.unwrap();

        for status in [&first, &second] {
            assert_eq!(status["pid"].as_u64(), Some(u64::from(std::process::id())));
            assert!(status["uptime_secs"].is_u64());
        }
        let first_uptime = first["uptime_secs"].as_u64().unwrap();
        let second_uptime = second["uptime_secs"].as_u64().unwrap();
        assert!(
            second_uptime >= first_uptime,
            "uptime_secs must be monotonic: {second_uptime} < {first_uptime}"
        );
    }

    fn test_client() -> JellyfinClient {
        let cfg = Config {
            server_url: "https://example.test".into(),
            user_id: "u".into(),
            access_token: "t".into(),
            ..Config::default()
        };
        JellyfinClient::new(&cfg).unwrap()
    }

    #[tokio::test]
    async fn oversized_ipc_line_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("ipc.sock");
        let client = test_client();
        let state = AppState::new();
        let server_sock = sock.clone();
        let handle = tokio::spawn(async move {
            let _ = serve_socket(&server_sock, client, state, false).await;
        });

        // Wait for socket to appear.
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(sock.exists(), "socket did not bind");

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        let big = vec![b'A'; 70_000];
        let _ = stream.write_all(&big).await;
        let _ = stream.shutdown().await;

        let mut buf = Vec::new();
        match tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf).await {
            Ok(_) => {
                let body = String::from_utf8_lossy(&buf);
                assert!(
                    body.is_empty() || body.contains("error"),
                    "expected error or closed connection for oversized line, got: {body:?}"
                );
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                ) => {}
            Err(e) => panic!("unexpected read error: {e}"),
        }
        handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_mode_is_0600_by_default_and_0666_when_allowed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();

        for (name, allow_other_uid, expected_mode) in [
            ("default.sock", false, 0o600),
            ("shared.sock", true, 0o666),
        ] {
            let sock = dir.path().join(name);
            let client = test_client();
            let state = AppState::new();
            let server_sock = sock.clone();
            let handle = tokio::spawn(async move {
                let _ = serve_socket(&server_sock, client, state, allow_other_uid).await;
            });

            for _ in 0..50 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, expected_mode,
                "socket {name} (allow_other_uid={allow_other_uid}) expected mode {expected_mode:o}, got {mode:o}"
            );
            handle.abort();
        }
    }

    #[tokio::test]
    async fn played_clears_unsent_marker_and_bumps_userdata_epoch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();

        let dir = tempfile::tempdir().unwrap();
        let live_video = dir.path().join("MyVideos149.db");
        let live_map = dir.path().join("map.db");
        {
            let conn = rusqlite::Connection::open(&live_video).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (idFile INTEGER PRIMARY KEY, strFilename TEXT, playCount INTEGER, lastPlayed TEXT);
                 CREATE TABLE bookmark (idBookmark INTEGER PRIMARY KEY, idFile INTEGER, timeInSeconds REAL, totalTimeInSeconds REAL, player TEXT, type INTEGER);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO files (idFile, strFilename, playCount, lastPlayed) VALUES (1, 'm1.mkv', 0, NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO bookmark (idFile, timeInSeconds, totalTimeInSeconds, player, type) VALUES (1, 120.0, 600.0, 'VideoPlayer', 1)",
                [],
            )
            .unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&live_map).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('m1', 'movie', 10, 1)",
                [],
            )
            .unwrap();
        }

        // Simulate a failed partial stop leaving an unsent marker.
        state.record_local_userdata_write("m1", false);
        assert!(state.has_unsent_local_userdata("m1"));
        // Delta captures its epoch BEFORE PLAYED succeeds.
        let delta_epoch_before_played = state.userdata_epoch();

        let resp = dispatch("PLAYED m1", &client, &state).await.unwrap();
        assert_eq!(resp, json!({"ok": true}));
        server.abort();

        // Marker is cleared and epoch advanced so the stale in-flight delta
        // snapshot fetched before PLAYED is rejected by apply_userdata_guarded.
        assert!(!state.has_unsent_local_userdata("m1"));
        assert!(state.userdata_epoch() > delta_epoch_before_played);

        let stale_item = crate::jellyfin::types::JellyfinItem {
            id: "m1".into(),
            item_type: "Movie".into(),
            user_data: Some(crate::jellyfin::types::UserData {
                played: false,
                play_count: Some(0),
                position_ticks: Some(1_200_000_000),
                last_played: None,
            }),
            ..Default::default()
        };
        let delta_err = crate::sync::apply_userdata_guarded(
            &state,
            &live_video,
            &live_map,
            "m1",
            &stale_item,
            delta_epoch_before_played,
        )
        .await
        .expect_err("stale pre-PLAYED delta must be rejected by epoch guard");
        assert!(
            delta_err
                .to_string()
                .contains("superseded by local playback"),
            "unexpected error: {delta_err}"
        );
    }

    #[tokio::test]
    async fn played_preserves_stop_that_began_before_and_finished_during_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let seen_tx = Arc::new(tokio::sync::Mutex::new(Some(seen_tx)));
        let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let server = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            if let Some(tx) = seen_tx.lock().await.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().await.take() {
                let _ = rx.await;
            }
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let cfg = Config {
            server_url: format!("http://{addr}"),
            user_id: "u1".into(),
            access_token: "tok".into(),
            ..Config::default()
        };
        let client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();

        // Stop begins BEFORE PLAYED captures its epoch snapshot.
        state.begin_local_userdata("m1").await;

        let played_client = client.clone();
        let played_state = Arc::clone(&state);
        let played_task =
            tokio::spawn(async move { dispatch("PLAYED m1", &played_client, &played_state).await });

        // Wait until PLAYED is in flight to the server (after epoch snapshot).
        seen_rx.await.unwrap();

        // Stop finishes writing with a failed server report while PLAYED is in flight.
        {
            let _g = state.userdata_lock.lock().await;
            state.record_local_userdata_write("m1", false);
            state.end_local_userdata_locked("m1").await;
        }
        assert!(state.has_unsent_local_userdata("m1"));

        // Release PLAYED response.
        let _ = release_tx.send(());
        assert_eq!(
            played_task.await.unwrap().unwrap(),
            json!({"ok": true})
        );
        server.abort();

        // The unsent marker from the stop that completed during PLAYED must survive.
        assert!(
            state.has_unsent_local_userdata("m1"),
            "PLAYED must not clear an unsent marker written after its epoch snapshot"
        );
    }

    #[tokio::test]
    async fn played_revalidates_canonical_gate_key_after_map_change() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let played_hits = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let played_hits_srv = Arc::clone(&played_hits);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let played_hits_srv = Arc::clone(&played_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.lines().next().unwrap_or("").contains("/PlayedItems/A") {
                        played_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let map_path = dir.path().join("map.db");
        {
            let conn = rusqlite::Connection::open(&map_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY, kind TEXT, kodi_id INTEGER, file_id INTEGER);
                 CREATE TABLE sibling_map (sibling_id TEXT PRIMARY KEY, primary_id TEXT, source_id TEXT);
                 CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT);
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('A', 'movie', 1, 1);",
            )
            .unwrap();
        }
        let cfg = Config {
            server_url: format!("http://{addr}"),
            server_id: Some("srv-1".into()),
            user_id: "u1".into(),
            access_token: "tok".into(),
            kodi_db_dir: dir.path().join("db"),
            staging_dir: dir.path().join("staging"),
            map_db_path: map_path.clone(),
            ..Config::default()
        };
        let _client = JellyfinClient::new(&cfg).unwrap();
        let state = AppState::new();
        *state.library_paths.write().await = Some(crate::state::LibraryPaths {
            kodi_db_dir: cfg.kodi_db_dir.clone(),
            map_db_path: map_path.clone(),
        });

        // Verify initial lookup resolves to A, then remap A -> B deterministically
        // after the initial lookup and while holding B's stop gate and swap_lock.
        assert_eq!(resolve_canonical_gate_key(&state, "A").await, "A");
        let gate_b = state.stop_gate("B").await;
        let stop_b = gate_b.lock().await;
        let swap_lock = crate::sync::schema::acquire_map_swap_lock(&map_path).unwrap();
        let initial_barrier = Arc::new(tokio::sync::Barrier::new(2));
        let initial_barrier_task = Arc::clone(&initial_barrier);

        let s_played = Arc::clone(&state);
        let mut played_task = tokio::spawn(async move {
            acquire_canonical_played_gate_with_hook(
                &s_played,
                "A",
                4,
                Some(&initial_barrier_task),
            )
            .await
        });

        // Wait deterministically until after the initial gate lookup returns "A";
        // swap_lock prevents acquire_canonical_played_gate from acquiring the map guard before remap.
        initial_barrier.wait().await;
        {
            let conn = rusqlite::Connection::open(&map_path).unwrap();
            conn.execute_batch(
                "DELETE FROM map WHERE jellyfin_id = 'A';
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 1, 1);
                 INSERT INTO sibling_map (sibling_id, primary_id, source_id) VALUES ('A', 'B', 'src-a');",
            )
            .unwrap();
        }
        drop(swap_lock);

        // PLAYED A must revalidate canonical ID B, drop gate A, and wait on gate B.
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(120),
            &mut played_task,
        )
        .await;
        assert!(
            blocked.is_err(),
            "PLAYED A must wait on canonical gate B after remap"
        );
        assert_eq!(
            played_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "PLAYED A must not reach server while gate B is held"
        );

        drop(stop_b);
        state.release_stop_gate("B", &gate_b).await;
        let (revalidated_key, reval_gate, reval_stop, reval_canon, _aliases, _mp, _mg) =
            played_task.await.unwrap().unwrap();
        assert_eq!(revalidated_key, "B");
        assert_eq!(reval_canon, "B");
        drop(_mg);
        drop(reval_stop);
        state.release_stop_gate(&revalidated_key, &reval_gate).await;
        server.abort();

        // Retry exhaustion must fail closed with Deferred instead of proceeding on a mismatched gate.
        {
            let conn = rusqlite::Connection::open(&map_path).unwrap();
            conn.execute_batch(
                "DELETE FROM map WHERE jellyfin_id = 'B';
                 DELETE FROM sibling_map WHERE sibling_id = 'A';
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('A', 'movie', 1, 1);",
            )
            .unwrap();
        }
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let barrier_task = Arc::clone(&barrier);
        let swap_lock = crate::sync::schema::acquire_map_swap_lock(&map_path).unwrap();
        let s_exhaust = Arc::clone(&state);
        let exhaust_task = tokio::spawn(async move {
            acquire_canonical_played_gate_with_hook(&s_exhaust, "A", 0, Some(&barrier_task)).await
        });
        // Wait deterministically until after the initial gate lookup returns "A";
        // swap_lock prevents exhaust_task from acquiring the map guard before remap.
        barrier.wait().await;
        {
            let conn = rusqlite::Connection::open(&map_path).unwrap();
            conn.execute_batch(
                "DELETE FROM map WHERE jellyfin_id = 'A';
                 INSERT INTO map (jellyfin_id, kind, kodi_id, file_id) VALUES ('B', 'movie', 1, 1);
                 INSERT INTO sibling_map (sibling_id, primary_id, source_id) VALUES ('A', 'B', 'src-a');",
            )
            .unwrap();
        }
        drop(swap_lock);
        let err = exhaust_task.await.unwrap().unwrap_err();
        assert!(
            matches!(err, crate::error::JellyError::Deferred(_)),
            "expected Deferred on gate retry exhaustion, got {err:?}"
        );
    }
}
