pub mod auth;
pub mod config;
pub mod error;
pub mod ipc;
pub mod jellyfin;
pub mod playback;
pub mod setup;
pub mod state;
pub mod sync;
pub mod widgets;

#[cfg(any(test, feature = "test-util"))]
pub mod testutil;
