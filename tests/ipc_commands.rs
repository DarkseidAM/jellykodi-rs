#![cfg(feature = "test-util")]

//! In-process integration tests for `ipc::dispatch`: every documented
//! command must route without an `"error"` payload, and a bad request must
//! not corrupt state.
//!
//! `dispatch` returns `Result<serde_json::Value, JellyError>`, so the
//! assertions below unwrap the `Result` instead of matching on the wire
//! string `handle_client` would serialize.
//!
//! The routed list below covers every command family except `PLAY`: it needs
//! `MediaSources` from a real `PlaybackInfo` response, which the testutil
//! mock does not serve. `PLAY`'s socket routing is pinned by
//! `e2e/tests/test_context.py` against the live daemon + fake.

use jellykodi_rs::ipc;
use jellykodi_rs::testutil::{client_and_state, spawn_mock, spawn_mock_with};

#[tokio::test]
async fn unknown_command_returns_error() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let err = ipc::dispatch("NOPE", &client, &state)
        .await
        .expect_err("unknown command must be rejected");
    assert!(err.to_string().contains("unknown command"), "{err}");
}

#[tokio::test]
async fn every_documented_command_is_routed() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    for line in [
        "STATUS",
        "RESYNC",
        "PRIME_WIDGETS",
        "REFRESH_WIDGETS",
        "PLAYED jf-movie-1080",
        "FAVORITE jf-movie-1080",
        "HELLO 4242",
        "WIDGET continue_watching",
        "LIBRARIES",
        "SEARCH jf",
        "BROWSE jf-boxset",
        "BROWSE collections 0 10",
        "BROWSE favorites all 0 10",
        "BROWSE library lib-movies 0 10",
        "NEXT jf-ep-b jf-show",
        "EVENT {\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":0.0,\"duration\":0.0}",
    ] {
        let reply = ipc::dispatch(line, &client, &state)
            .await
            .unwrap_or_else(|e| panic!("{line} -> {e}"));
        assert!(
            reply.as_object().is_none_or(|o| !o.contains_key("error")),
            "{line} -> {reply}"
        );
    }
}

#[tokio::test]
async fn libraries_command_returns_serialized_supported_views() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);

    let reply = ipc::dispatch("LIBRARIES", &client, &state).await.unwrap();
    let views = reply.as_array().unwrap();

    assert_eq!(views.len(), 4);
    assert_eq!(views[0]["id"], "lib-movies");
    assert_eq!(views[0]["name"], "Movies");
    assert_eq!(views[0]["collection_type"], "movies");
    assert_eq!(views[1]["id"], "lib-tv");
    assert_eq!(views[2]["id"], "lib-boxsets");
    assert_eq!(views[3]["id"], "lib-boxsets-2");
}

#[tokio::test]
async fn browse_collections_returns_next_page_over_ipc() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);

    let reply = ipc::dispatch("BROWSE collections 0 2", &client, &state)
        .await
        .unwrap();
    let items = reply.as_array().unwrap();

    assert_eq!(items.len(), 3);
    assert_eq!(items[2]["title"], "Next page");
    assert_eq!(items[2]["is_folder"], true);
    assert_eq!(items[2]["is_playable"], false);
    assert!(
        items[2]["plugin_url"]
            .as_str()
            .unwrap()
            .contains("type=collections")
    );
}

#[tokio::test]
async fn resync_is_idempotent_while_pending() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);

    let first = ipc::dispatch("RESYNC", &client, &state).await.unwrap();
    assert_eq!(first["queued"].as_bool(), Some(true));
    assert_eq!(first["already_pending"].as_bool(), Some(false));
    assert_eq!(first["already_running"].as_bool(), Some(false));

    // Nothing consumes the pending request in-process, so a second RESYNC
    // reports already_pending instead of queueing a fresh one.
    let second = ipc::dispatch("RESYNC", &client, &state).await.unwrap();
    assert_eq!(second["queued"].as_bool(), Some(true));
    assert_eq!(second["already_pending"].as_bool(), Some(true));
    assert_eq!(second["already_running"].as_bool(), Some(false));

    // Once a worker takes the pending request, the next RESYNC is new again.
    assert!(state.take_pending_resync());
    let third = ipc::dispatch("RESYNC", &client, &state).await.unwrap();
    assert_eq!(third["already_pending"].as_bool(), Some(false));
}

#[tokio::test]
async fn malformed_event_json_returns_error_and_keeps_state() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let err = ipc::dispatch("EVENT {not json", &client, &state)
        .await
        .expect_err("malformed event json must be rejected");
    assert!(err.to_string().contains("json:"), "{err}");
    let status = ipc::dispatch("STATUS", &client, &state)
        .await
        .expect("state survives the malformed event");
    assert!(status.to_string().contains("\"online\""), "{status}");
}

#[tokio::test]
async fn library_transition_gates_playback_events_and_actions() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    state.set_library_transition_pending(true);
    let reply = ipc::dispatch(
        "EVENT {\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":0.0,\"duration\":0.0}",
        &client,
        &state,
    )
    .await
    .unwrap();
    assert_eq!(reply["ignored"], "transition_pending");
    assert!(mock.paths().is_empty(), "no account-bound request: {:?}", mock.paths());

    for line in [
        "PLAY list-movie",
        "PLAYED list-movie",
        "FAVORITE list-movie",
        "NEXT list-movie series-1",
    ] {
        let err = ipc::dispatch(line, &client, &state).await.unwrap_err();
        assert!(
            err.to_string().contains("library rebuild in progress"),
            "{line}: {err}"
        );
    }
    assert!(mock.paths().is_empty());

    state.set_library_transition_pending(false);
    let untagged = ipc::dispatch(
        "EVENT {\"event\":\"progress\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":1.0,\"duration\":10.0}",
        &client,
        &state,
    )
    .await
    .unwrap();
    assert_eq!(untagged["ignored"], "untagged_account");
    assert!(mock.paths().is_empty(), "untagged event must not reach the client");

    let reply = ipc::dispatch(
        "EVENT {\"event\":\"progress\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":1.0,\"duration\":10.0,\"account_key\":\"other|u1\"}",
        &client,
        &state,
    )
    .await
    .unwrap();
    assert_eq!(reply["ignored"], "stale_account");
    assert!(mock.paths().is_empty(), "stale event must not reach the new client");
}

#[tokio::test]
async fn fenced_terminal_event_clears_accepted_playback_state() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    state.begin_playback("list-movie", "ps-1");
    state.set_playing(true);
    state.set_library_transition_pending(true);

    let reply = ipc::dispatch(
        "EVENT {\"event\":\"stopped\",\"item_id\":\"list-movie\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0}",
        &client,
        &state,
    )
    .await
    .unwrap();
    assert_eq!(reply["ignored"], "transition_pending");
    assert!(!state.is_playing(), "matching terminal event must clear playing");
    assert!(mock.paths().is_empty());

    state.begin_playback("list-movie", "ps-2");
    state.set_playing(true);
    let mismatch = ipc::dispatch(
        "EVENT {\"event\":\"stopped\",\"item_id\":\"list-movie\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0}",
        &client,
        &state,
    )
    .await
    .unwrap();
    assert_eq!(mismatch["ignored"], "transition_pending");
    assert!(state.is_playing(), "superseded session must not clear newer playback");
}

#[tokio::test]
async fn deferred_terminal_event_replays_after_verification() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let key = client.account_key();
    state.record_admitted_play_session("ps-1", &key, None);
    state.begin_playback("list-movie", "ps-1");
    state.set_playing(true);
    state.set_library_transition_pending(true);
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    let reply = ipc::dispatch(&line, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "transition_pending");
    assert!(mock.paths().is_empty());

    let deferred = state.clear_transition_and_take_deferred();
    ipc::replay_deferred_terminals(deferred, &client, &state).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "deferred terminal must replay: {:?}",
        mock.paths()
    );
    assert!(!state.is_playing());
}

#[tokio::test]
async fn deferred_untagged_terminal_event_keeps_admitted_account_key() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let key = client.account_key();
    state.record_admitted_play_session("ps-1", &key, None);
    state.begin_playback("list-movie", "ps-1");
    state.set_playing(true);
    state.set_reject_untagged_playback(true);
    state.set_library_transition_pending(true);
    let line = "EVENT {\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0}";
    let reply = ipc::dispatch(line, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "transition_pending");
    let deferred = state.clear_transition_and_take_deferred();
    ipc::replay_deferred_terminals(deferred, &client, &state).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "deferred untagged stop must report after replay: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn untagged_stop_admitted_before_fence_is_deferred_and_replayed() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    state.begin_playback("list-movie", "ps-1");
    state.set_playing(true);
    let gate = state.stop_gate("list-movie").await;
    let held = gate.lock().await;
    let line = "EVENT {\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0}";
    ipc::dispatch(line, &client, &state).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    state.set_library_transition_pending(true);
    state.set_reject_untagged_playback(true);
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "stop report must wait while fenced"
    );
    let deferred = state.clear_transition_and_take_deferred();
    assert!(!deferred.is_empty(), "untagged stop must be deferred");
    ipc::replay_deferred_terminals(deferred, &client, &state).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "deferred untagged stop must report after replay: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn deferred_terminal_replay_preserves_newer_playing_state() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let key = client.account_key();
    state.record_admitted_play_session("ps-1", &key, None);
    state.begin_playback("list-movie", "ps-1");
    state.set_playing(true);
    state.set_library_transition_pending(true);
    let stopped = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    let reply = ipc::dispatch(&stopped, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "transition_pending");
    let deferred = state.clear_transition_and_take_deferred();

    let started = format!(
        "EVENT {{\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-2\",\"pos\":0.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    ipc::dispatch(&started, &client, &state).await.unwrap();
    assert!(state.is_playing());

    ipc::replay_deferred_terminals(deferred, &client, &state).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "deferred terminal must still report: {:?}",
        mock.paths()
    );
    assert!(
        state.is_playing(),
        "replaying an old terminal must not clear newer playback state"
    );
}

#[tokio::test]
async fn deferred_terminal_event_is_discarded_after_account_change() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    client.adopt_server_identity("srv-a");
    let old_key = client.account_key();
    state.begin_playback("list-movie", "ps-1");
    state.set_playing(true);
    state.set_library_transition_pending(true);
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{old_key}\"}}"
    );
    let reply = ipc::dispatch(&line, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "transition_pending");

    client.adopt_server_identity("srv-b");
    let deferred = state.clear_transition_and_take_deferred();
    ipc::replay_deferred_terminals(deferred, &client, &state).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        mock.paths().is_empty(),
        "deferred event from a changed account must be discarded: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn started_during_transition_fence_is_tracked_and_reported() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let key = client.account_key();
    state.set_library_transition_pending(true);
    let started = format!(
        "EVENT {{\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":0.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    let reply = ipc::dispatch(&started, &client, &state).await.unwrap();
    assert!(reply.get("ignored").is_none(), "{reply}");
    assert!(state.is_playing());
    assert!(
        mock.paths().iter().any(|p| p.contains("/Sessions/Playing")),
        "started during fence must be reported: {:?}",
        mock.paths()
    );
}

fn seed_library_fixture(
    temp: &tempfile::TempDir,
    client: &jellykodi_rs::jellyfin::JellyfinClient,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let video_db = temp.path().join("MyVideos150.db");
    let map_path = temp.path().join("map.db");
    let mut conn = jellykodi_rs::sync::schema::open_fresh_db(&video_db).unwrap();
    let mut cache = jellykodi_rs::sync::schema::FkCache::init(&conn).unwrap();
    let movie = jellykodi_rs::jellyfin::types::JellyfinItem {
        id: "list-movie".into(),
        name: "Movie".into(),
        item_type: "Movie".into(),
        ..Default::default()
    };
    jellykodi_rs::sync::schema::bulk_insert_items(&mut conn, &mut cache, client, &[movie], 0)
        .unwrap();
    jellykodi_rs::sync::schema::finalize_staging_db(&mut conn).unwrap();
    jellykodi_rs::sync::schema::MapDb::rebuild_and_finalize(
        &map_path,
        1,
        &cache.take_map(),
        &[],
        false,
        "2026-01-01T00:00:00Z",
    )
    .unwrap();
    drop(conn);
    (video_db, map_path)
}

#[tokio::test]
async fn untagged_started_for_admitted_session_is_tracked_during_fence() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    state.record_admitted_play_session("ps-admitted", &client.account_key(), None);
    state.set_library_transition_pending(true);
    let started = "EVENT {\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-admitted\",\"pos\":0.0,\"duration\":10.0}";
    let reply = ipc::dispatch(started, &client, &state).await.unwrap();
    assert!(reply.get("ignored").is_none(), "{reply}");
    assert!(state.is_playing());
    assert!(
        mock.paths().iter().any(|p| p.contains("/Sessions/Playing")),
        "admitted untagged started must be reported: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn untagged_started_without_session_id_is_rejected_as_ambiguous() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    state.set_library_transition_pending(true);
    let started = "EVENT {\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"\",\"pos\":0.0,\"duration\":10.0}";
    let reply = ipc::dispatch(started, &client, &state).await.unwrap();
    assert!(reply.get("ignored").is_some(), "{reply}");
    assert!(!state.is_playing());
    assert!(mock.paths().is_empty());
}

#[tokio::test]
async fn repeated_admissions_use_per_session_provenance() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    client.adopt_server_identity("srv-a");
    let old_key = client.account_key();
    state.record_admitted_play_session("local-a", &old_key, Some("srv-a"));
    client.adopt_server_identity("srv-b");
    let new_key = client.account_key();
    state.record_admitted_play_session("local-b", &new_key, Some("srv-b"));
    state.set_library_transition_pending(true);

    let started = "EVENT {\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"local-b\",\"pos\":0.0,\"duration\":10.0}";
    let reply = ipc::dispatch(started, &client, &state).await.unwrap();
    assert!(reply.get("ignored").is_none(), "{reply}");
    assert!(state.is_playing());

    // A delayed untagged event from the superseded admission is rejected.
    state.set_library_transition_pending(false);
    let delayed = "EVENT {\"event\":\"progress\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"local-a\",\"pos\":1.0,\"duration\":10.0}";
    let delayed_reply = ipc::dispatch(delayed, &client, &state).await.unwrap();
    assert_eq!(delayed_reply["ignored"], "stale_account");
}

#[tokio::test]
async fn delayed_started_after_stopped_does_not_reactivate_playback() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let key = client.account_key();
    let stopped = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    ipc::dispatch(&stopped, &client, &state).await.unwrap();
    assert!(!state.is_playing());
    let started = format!(
        "EVENT {{\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":0.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    let reply = ipc::dispatch(&started, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "already_stopped");
    assert!(!state.is_playing());
}

#[tokio::test]
async fn started_during_fence_is_not_reported_for_different_server_identity() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    client.adopt_server_identity("srv-a");
    let key = client.account_key();
    state.set_library_transition_pending(true);
    state.set_transition_identity_server_id(Some("srv-b".into()));
    let started = format!(
        "EVENT {{\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":0.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    let reply = ipc::dispatch(&started, &client, &state).await.unwrap();
    assert!(reply.get("ignored").is_some(), "{reply}");
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing")),
        "old-account start must not report to a different server: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn untagged_started_for_admitted_session_is_rejected_after_account_change() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    client.adopt_server_identity("srv-old");
    state.record_admitted_play_session("ps-old", &client.account_key(), Some("srv-old"));
    client.adopt_server_identity("srv-new");
    state.set_library_transition_pending(true);
    let started = "EVENT {\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-old\",\"pos\":0.0,\"duration\":10.0}";
    let reply = ipc::dispatch(started, &client, &state).await.unwrap();
    assert!(reply.get("ignored").is_some(), "{reply}");
    assert!(!state.is_playing());
    assert!(mock.paths().is_empty());
}

#[tokio::test]
async fn stop_local_write_uses_identity_admitted_before_awaits() {
    let mock = spawn_mock_with(Some("/Users/u1/Items/list-movie"), None);
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        server_id: Some("old-srv".into()),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });

    let key = client.account_key();
    state.begin_playback("list-movie", "ps-1");
    state.set_playing(true);
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    let widgets_guard = state.widgets.write().await;
    let dispatch_task = tokio::spawn({
        let client = client.clone();
        let state = std::sync::Arc::clone(&state);
        async move { ipc::dispatch(&line, &client, &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    client.adopt_server_identity("new-srv");
    drop(widgets_guard);
    dispatch_task.await.unwrap().unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let conn = rusqlite::Connection::open(&video_db).unwrap();
    let bookmarks: i64 = conn
        .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        bookmarks, 0,
        "local stop write must be skipped after an identity change"
    );
}

#[tokio::test]
async fn stop_local_write_is_skipped_while_recovery_journal_exists() {
    let mock = spawn_mock();
    let (client, _state) = client_and_state(&mock);
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    std::fs::write(
        jellykodi_rs::sync::publication_journal_path(&map_path),
        b"{}",
    )
    .unwrap();
    ipc::apply_stop_local_update(jellykodi_rs::ipc::StopLocalUpdate {
        kodi_db_dir: temp.path(),
        map_db_path: &map_path,
        item_id: "list-movie",
        pos: 5.0,
        duration: 10.0,
        stopped_ok: true,
        fetched_item: None,
        admitted_account_key: "",
        admitted_library_server_id: None,
    })
    .await;
    let conn = rusqlite::Connection::open(&video_db).unwrap();
    let bookmarks: i64 = conn
        .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        bookmarks, 0,
        "local stop write must be skipped while recovery is pending"
    );
}

#[tokio::test]
async fn stop_local_write_skips_endpoint_key_for_changed_library_identity() {
    let mock = spawn_mock();
    let (client, _state) = client_and_state(&mock);
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "new-srv".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();

    // A stop admitted with the endpoint fallback for the old library must not
    // write into the replacement library now stored in the map.
    ipc::apply_stop_local_update(jellykodi_rs::ipc::StopLocalUpdate {
        kodi_db_dir: temp.path(),
        map_db_path: &map_path,
        item_id: "list-movie",
        pos: 5.0,
        duration: 10.0,
        stopped_ok: true,
        fetched_item: None,
        admitted_account_key: "endpoint:http://jf.test|u1",
        admitted_library_server_id: Some("old-srv"),
    })
    .await;
    let conn = rusqlite::Connection::open(&video_db).unwrap();
    let bookmarks: i64 = conn
        .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bookmarks, 0);

    // The same endpoint admission writes when the library identity is unchanged.
    ipc::apply_stop_local_update(jellykodi_rs::ipc::StopLocalUpdate {
        kodi_db_dir: temp.path(),
        map_db_path: &map_path,
        item_id: "list-movie",
        pos: 5.0,
        duration: 10.0,
        stopped_ok: true,
        fetched_item: None,
        admitted_account_key: "endpoint:http://jf.test|u1",
        admitted_library_server_id: Some("new-srv"),
    })
    .await;
    let bookmarks: i64 = conn
        .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bookmarks, 1);
}

#[tokio::test]
async fn stop_without_provenance_skips_endpoint_write_after_publication() {
    let mock = spawn_mock();
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "old-srv".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path.clone(),
    });

    let key = client.account_key();
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    // Hold the library paths while a publication replaces the library identity
    // before the event can read the current server ID.
    let paths_guard = state.library_paths.write().await;
    let dispatch_task = tokio::spawn({
        let client = client.clone();
        let state = std::sync::Arc::clone(&state);
        async move { ipc::dispatch(&line, &client, &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "new-srv".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    drop(paths_guard);
    dispatch_task.await.unwrap().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "unbound endpoint stop must not report: {:?}",
        mock.paths()
    );
    let conn = rusqlite::Connection::open(&video_db).unwrap();
    let bookmarks: i64 = conn
        .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        bookmarks, 0,
        "unbound endpoint stop must not write into the replacement library"
    );
}

#[tokio::test]
async fn stop_without_provenance_skips_endpoint_write_after_server_adoption() {
    let mock = spawn_mock();
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "new-srv".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });

    let old_endpoint_key = client.account_key();
    client.adopt_server_identity("new-srv");
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{old_endpoint_key}\"}}"
    );
    ipc::dispatch(&line, &client, &state).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "endpoint stop after server adoption must not report: {:?}",
        mock.paths()
    );
    let conn = rusqlite::Connection::open(&video_db).unwrap();
    let bookmarks: i64 = conn
        .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        bookmarks, 0,
        "endpoint stop after server adoption must not write into the replacement library"
    );
}

#[tokio::test]
async fn stop_report_deferred_during_fence_is_replayed() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "srv-map".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });
    state.record_admitted_play_session("ps-retry", &client.account_key(), Some("srv-map"));

    let gate = state.stop_gate("list-movie").await;
    let held = gate.lock().await;
    let line = "EVENT {\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-retry\",\"pos\":5.0,\"duration\":10.0}";
    let dispatch_task = tokio::spawn({
        let client = client.clone();
        let state = std::sync::Arc::clone(&state);
        async move { ipc::dispatch(line, &client, &state).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    state.set_library_transition_pending(true);
    drop(held);
    dispatch_task.await.unwrap().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "stop report must wait during the fence"
    );
    let deferred = state.clear_transition_and_take_deferred();
    assert!(
        !deferred.is_empty(),
        "same-account terminal event must stay retryable"
    );
    ipc::replay_deferred_terminals(deferred, &client, &state).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "deferred stop report must be replayed: {:?}",
        mock.paths()
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut bookmarks = 0i64;
    while std::time::Instant::now() < deadline {
        let conn = rusqlite::Connection::open(&video_db).unwrap();
        bookmarks = conn
            .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
            .unwrap();
        if bookmarks == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(bookmarks, 1);
}

#[tokio::test]
async fn endpoint_session_without_library_id_reports_after_same_server_binding() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "srv-map".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });
    let key = client.account_key();
    state.record_admitted_play_session_with_library(
        "ps-bind",
        &key,
        || None,
        Some("srv-map"),
    );
    state.begin_playback("list-movie", "ps-bind");
    state.bind_unbound_playback_provenance("srv-map");
    let line = "EVENT {\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-bind\",\"pos\":5.0,\"duration\":10.0}";
    ipc::dispatch(line, &client, &state).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "bound endpoint session must report the stop: {:?}",
        mock.paths()
    );
    let mut bookmarks = 0i64;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        let conn = rusqlite::Connection::open(&video_db).unwrap();
        bookmarks = conn
            .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
            .unwrap();
        if bookmarks == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(bookmarks, 1);
}

#[tokio::test]
async fn verified_endpoint_binding_survives_restart_for_stop_report() {
    let mock = spawn_mock();
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let endpoint_key = client.account_key();
    client.adopt_startup_server_identity("srv-map", true);
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "srv-map".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    jellykodi_rs::sync::schema::MapDb::set_meta(
        &map_path,
        "endpoint_session_bindings",
        r#"{"server_id":"srv-map","sessions":["ps-1"]}"#,
    )
    .unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });
    let progress = format!(
        "EVENT {{\"event\":\"progress\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":1.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    let reply = ipc::dispatch(&progress, &client, &state).await.unwrap();
    assert!(reply.get("ignored").is_none(), "{reply}");
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Progress")),
        "verified endpoint session must report progress after restart: {:?}",
        mock.paths()
    );
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    ipc::dispatch(&line, &client, &state).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "verified endpoint session must report after restart: {:?}",
        mock.paths()
    );
    let mut bookmarks = 0i64;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        let conn = rusqlite::Connection::open(&video_db).unwrap();
        bookmarks = conn
            .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
            .unwrap();
        if bookmarks == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(bookmarks, 1);
}

#[tokio::test]
async fn delayed_endpoint_stop_from_previous_library_is_rejected_after_restart() {
    let mock = spawn_mock();
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let endpoint_key = client.account_key();
    client.adopt_startup_server_identity("srv-b", true);
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "srv-b".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    jellykodi_rs::sync::schema::MapDb::set_meta(
        &map_path,
        "endpoint_session_bindings",
        r#"{"server_id":"srv-a","sessions":["ps-old"]}"#,
    )
    .unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });
    let started = format!(
        "EVENT {{\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-old\",\"pos\":0.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    let started_reply = ipc::dispatch(&started, &client, &state).await.unwrap();
    assert!(started_reply.get("ignored").is_some(), "{started_reply}");
    let progress = format!(
        "EVENT {{\"event\":\"progress\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-old\",\"pos\":1.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    let progress_reply = ipc::dispatch(&progress, &client, &state).await.unwrap();
    assert!(progress_reply.get("ignored").is_some(), "{progress_reply}");
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing")),
        "unbound endpoint start/progress must not report: {:?}",
        mock.paths()
    );
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-old\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    ipc::dispatch(&line, &client, &state).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "old library endpoint stop must not report for the replacement: {:?}",
        mock.paths()
    );
    let conn = rusqlite::Connection::open(&video_db).unwrap();
    let bookmarks: i64 = conn
        .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bookmarks, 0);
    assert_eq!(
        state.cw_optimistic_len(),
        0,
        "unbound endpoint stop must not update Continue Watching cache"
    );
}

#[tokio::test]
async fn unverified_endpoint_session_is_rejected_after_replacement_publication() {
    let mock = spawn_mock();
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let endpoint_key = client.account_key();
    client.adopt_startup_server_identity("srv-b", true);
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let (_video_db, map_path) = seed_library_fixture(&temp, &client);
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "srv-b".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });
    state.record_admitted_play_session("ps-unverified", &endpoint_key, None);
    let started = format!(
        "EVENT {{\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-unverified\",\"pos\":0.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    let reply = ipc::dispatch(&started, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "endpoint_unbound");
    let progress = format!(
        "EVENT {{\"event\":\"progress\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-unverified\",\"pos\":1.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    let reply = ipc::dispatch(&progress, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "endpoint_unbound");
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing")),
        "unverified endpoint session must not report: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn unverified_endpoint_session_is_rejected_when_map_identity_read_fails() {
    let mock = spawn_mock();
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let endpoint_key = client.account_key();
    client.adopt_startup_server_identity("srv-b", true);
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let map_path = temp.path().join("corrupt_map.db");
    std::fs::write(&map_path, b"not a sqlite database").unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });
    state.record_admitted_play_session("ps-unverified", &endpoint_key, None);
    let started = format!(
        "EVENT {{\"event\":\"started\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-unverified\",\"pos\":0.0,\"duration\":10.0,\"account_key\":\"{endpoint_key}\"}}"
    );
    let reply = ipc::dispatch(&started, &client, &state).await.unwrap();
    assert_eq!(reply["ignored"], "endpoint_unbound");
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing")),
        "identity read failure must reject endpoint playback events: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn endpoint_session_bound_during_stop_is_reported() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let temp = tempfile::tempdir().unwrap();
    let (video_db, map_path) = seed_library_fixture(&temp, &client);
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path.clone(),
    });
    let key = client.account_key();
    state.record_admitted_play_session_with_library(
        "ps-bind",
        &key,
        || None,
        Some("srv-map"),
    );
    state.begin_playback("list-movie", "ps-bind");
    let gate = state.stop_gate("list-movie").await;
    let held = gate.lock().await;
    let line = "EVENT {\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-bind\",\"pos\":5.0,\"duration\":10.0}";
    ipc::dispatch(line, &client, &state).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    jellykodi_rs::sync::schema::MapDb::set_library_identity(
        &map_path,
        &jellykodi_rs::sync::schema::LibraryIdentity {
            server_id: "srv-map".into(),
            user_id: "u1".into(),
            server_url: "http://jf.test".into(),
        },
    )
    .unwrap();
    client.adopt_server_identity("srv-map");
    state.bind_unbound_playback_provenance("srv-map");
    drop(held);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline
        && !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped"))
    {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "session bound before the guarded check must report: {:?}",
        mock.paths()
    );
    let mut bookmarks = 0i64;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        let conn = rusqlite::Connection::open(&video_db).unwrap();
        bookmarks = conn
            .query_row("SELECT COUNT(*) FROM bookmark", [], |r| r.get(0))
            .unwrap();
        if bookmarks == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(bookmarks, 1);
}

#[tokio::test]
async fn stop_report_is_skipped_when_map_identity_cannot_be_read() {
    let mock = spawn_mock();
    let client = jellykodi_rs::jellyfin::JellyfinClient::new(&jellykodi_rs::config::Config {
        server_url: mock.base.clone(),
        server_id: Some("srv-map".into()),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..jellykodi_rs::config::Config::default()
    })
    .unwrap();
    let state = std::sync::Arc::new(jellykodi_rs::state::AppState::with_tuning(
        jellykodi_rs::state::Tuning::default(),
    ));
    let temp = tempfile::tempdir().unwrap();
    let map_path = temp.path().join("map.db");
    std::fs::write(&map_path, b"not a sqlite database").unwrap();
    *state.library_paths.write().await = Some(jellykodi_rs::state::LibraryPaths {
        kodi_db_dir: temp.path().to_path_buf(),
        map_db_path: map_path,
    });
    let key = client.account_key();
    let line = format!(
        "EVENT {{\"event\":\"stopped\",\"item_id\":\"list-movie\",\"media_source_id\":\"src-1\",\"play_session_id\":\"ps-1\",\"pos\":5.0,\"duration\":10.0,\"account_key\":\"{key}\"}}"
    );
    ipc::dispatch(&line, &client, &state).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(
        !mock
            .paths()
            .iter()
            .any(|p| p.contains("/Sessions/Playing/Stopped")),
        "stop report must be skipped when the guarded identity cannot be read: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn play_with_stale_account_key_is_rejected_before_resolving() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let err = ipc::dispatch("PLAY list-movie - other|u1", &client, &state)
        .await
        .expect_err("stale play must be rejected");
    assert!(err.to_string().contains("account changed"), "{err}");
    assert!(mock.paths().is_empty());
}

#[tokio::test]
async fn next_with_stale_account_key_is_ignored() {
    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);
    let reply = ipc::dispatch("NEXT jf-ep-b jf-show other|u1", &client, &state)
        .await
        .unwrap();
    assert_eq!(reply["ignored"], "stale_account");
    assert!(reply["id"].is_null());
    assert!(mock.paths().is_empty());

    let ok = ipc::dispatch(
        &format!("NEXT jf-ep-b jf-show {}", client.account_key()),
        &client,
        &state,
    )
    .await
    .unwrap();
    assert!(ok.get("ignored").is_none(), "{ok}");
    assert!(
        mock.paths()
            .iter()
            .any(|p| p.contains("/Shows/jf-show/Episodes")),
        "matching NEXT must reach Jellyfin: {:?}",
        mock.paths()
    );
}

#[tokio::test]
async fn status_exposes_library_upgrade_fields() {
    use jellykodi_rs::state::LibraryUpgradeNotice;
    use serde_json::json;

    let mock = spawn_mock();
    let (client, state) = client_and_state(&mock);

    let initial = ipc::dispatch("STATUS", &client, &state).await.unwrap();
    assert_eq!(initial["library_upgrade_gen"], json!(0));
    assert!(initial["library_upgrade_notice"].is_null(), "{initial}");

    state
        .record_library_upgrade_notice(LibraryUpgradeNotice::Succeeded {
            version: 1,
            items: 42,
        })
        .await;
    let after_ok = ipc::dispatch("STATUS", &client, &state).await.unwrap();
    assert_eq!(after_ok["library_upgrade_gen"], json!(1));
    assert_eq!(
        after_ok["library_upgrade_notice"],
        json!({
            "kind": "succeeded",
            "version": 1,
            "items": 42,
        })
    );

    state
        .record_library_upgrade_notice(LibraryUpgradeNotice::Failed {
            version: 1,
            attempts: 3,
            reason: "boom".into(),
        })
        .await;
    let after_fail = ipc::dispatch("STATUS", &client, &state).await.unwrap();
    assert_eq!(after_fail["library_upgrade_gen"], json!(2));
    assert_eq!(
        after_fail["library_upgrade_notice"],
        json!({
            "kind": "failed",
            "version": 1,
            "attempts": 3,
            "reason": "boom",
        })
    );
}
