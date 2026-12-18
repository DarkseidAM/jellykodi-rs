#![cfg(feature = "test-util")]

//! In-process integration tests for `ipc::dispatch`: every documented
//! command must route without an `"error"` payload, and a bad request must
//! not corrupt state.
//!
//! `dispatch` returns `Result<serde_json::Value, JellyError>`, so the
//! assertions below unwrap the `Result` instead of matching on the wire
//! string `handle_client` would serialize.

use jellykodi_rs::ipc;
use jellykodi_rs::testutil::{client_and_state, spawn_mock};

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
    ] {
        let reply = ipc::dispatch(line, &client, &state)
            .await
            .unwrap_or_else(|e| panic!("{line} -> {e}"));
        assert!(
            !reply.to_string().contains("\"error\""),
            "{line} -> {reply}"
        );
    }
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
