use clap::Parser;
use jellykodi_rs::config::Config;
use jellykodi_rs::jellyfin::{self, JellyfinClient};
use jellykodi_rs::state::{self, AppState, Tuning};
use jellykodi_rs::{ipc, sync};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "jellykodi-rs", version, about = "Jellyfin 12 hybrid sidecar for Kodi")]
struct Args {
    /// Path to JSON config (server URL, token, paths).
    #[arg(long, env = "JELLYKODI_CONFIG")]
    config: PathBuf,

    /// Skip initial background sync workers (IPC + widgets only).
    #[arg(long, default_value_t = false)]
    ipc_only: bool,
}

#[tokio::main]
async fn main() {
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.get(1).map(String::as_str) == Some("setup") {
        let code = jellykodi_rs::setup::run_cli(&raw_args[2..]).await;
        std::process::exit(code);
    }

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()))
        .init();

    let args = Args::parse();
    let cfg = match Config::load(&args.config) {
        Ok(c) => c,
        Err(e) => {
            error!("config error: {e}");
            std::process::exit(1);
        }
    };

    info!(
        "jellykodi-rs {} starting; server={} (Jellyfin 12.x API)",
        env!("CARGO_PKG_VERSION"),
        cfg.server_url
    );

    let (publication_recovery_ok, recovery_resync_required) =
        match sync::recover_unfinished_publication(&cfg) {
            Ok(resync_required) => (true, resync_required),
            Err(e) => {
                error!("unfinished library publication recovery failed: {e}");
                (false, false)
            }
        };

    let client = match JellyfinClient::new(&cfg) {
        Ok(c) => c,
        Err(e) => {
            error!("http client: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = client.ensure_token().await {
        tracing::warn!("initial token acquisition failed: {e}");
    }

    let (initial_online, probed_server_id) = match client.public_server_info().await {
        Ok(info) => {
            info!("jellyfin reachable");
            (
                true,
                (!info.id.is_empty()).then_some(info.id),
            )
        }
        Err(e) => {
            error!("jellyfin ping failed: {e}");
            // Continue — offline browse still useful once DB exists.
            (false, None)
        }
    };

    let stored_library_server_id = sync::schema::MapDb::library_identity(&cfg.map_db_path)
        .ok()
        .flatten()
        .map(|identity| identity.server_id);
    if let Some(server_id) =
        sync::resolve_startup_server_id(&cfg, probed_server_id.as_deref())
    {
        let same_stored_library =
            stored_library_server_id.as_deref() == Some(server_id.as_str());
        client.adopt_startup_server_identity(&server_id, same_stored_library);
    }

    let state = AppState::with_tuning(Tuning::from_config(&cfg));
    state.set_online(initial_online);
    state.set_publication_recovery_pending(!publication_recovery_ok);
    if let (Some(stored), Some(probed)) =
        (&stored_library_server_id, &probed_server_id)
        && stored != probed
    {
        state.set_transition_identity_server_id(Some(probed.clone()));
    }
    *state.library_paths.write().await = Some(state::LibraryPaths {
        kodi_db_dir: cfg.kodi_db_dir.clone(),
        map_db_path: cfg.map_db_path.clone(),
    });
    // Establish account-transition protections before serving account-bound IPC
    // in both full and --ipc-only modes so old playback events can never reach
    // the new client. --ipc-only only disables background sync workers.
    let transition_required =
        sync::identity_transition_required(&cfg, probed_server_id.as_deref());
    if transition_required || !publication_recovery_ok {
        sync::mark_untagged_playback_blocked(&cfg);
    }
    state.set_library_transition_pending(
        !publication_recovery_ok || transition_required || recovery_resync_required,
    );
    state.set_reject_untagged_playback(
        sync::untagged_playback_blocked(&cfg) || state.reject_untagged_playback(),
    );
    if recovery_resync_required {
        state.request_resync();
    }

    let sock = cfg.socket_path.clone();
    let allow_other_uid = cfg.ipc_allow_other_uid;
    let ipc_client = client.clone();
    let ipc_state = Arc::clone(&state);
    let mut ipc_task = tokio::spawn(async move {
        if let Err(e) = ipc::serve_socket(&sock, ipc_client, ipc_state, allow_other_uid).await {
            error!("ipc server exited: {e}");
        }
    });

    let ws_client = client.clone();
    let ws_state = Arc::clone(&state);
    let mut ws_task = tokio::spawn(async move {
        jellyfin::ws::run_websocket_loop(ws_client, ws_state).await;
    });

    let mut sync_task = if args.ipc_only {
        let sync_client = client.clone();
        let sync_cfg = cfg.clone();
        let sync_state = Arc::clone(&state);
        tokio::spawn(async move {
            sync::run_ipc_maintenance(sync_client, sync_cfg, sync_state).await;
        })
    } else {
        let sync_client = client.clone();
        let sync_cfg = cfg.clone();
        let sync_state = Arc::clone(&state);
        tokio::spawn(async move {
            sync::run_sync_workers(sync_client, sync_cfg, sync_state).await;
        })
    };

    tokio::select! {
        _ = &mut ipc_task => error!("ipc task ended"),
        _ = &mut ws_task => error!("ws task ended"),
        _ = &mut sync_task => error!("sync task ended"),
        _ = shutdown_signal() => {
            info!("shutdown");
        }
    }

    state.request_shutdown();
    ws_task.abort();
    // Keep IPC alive while sync_task drains and while a blocking DB swap finishes
    // so STATUS stays responsive until the process exits.
    if args.ipc_only {
        sync_task.abort();
    } else {
        if !sync_task.is_finished()
            && tokio::time::timeout(std::time::Duration::from_secs(3), &mut sync_task)
                .await
                .is_err()
        {
            sync_task.abort();
            let _ = (&mut sync_task).await;
        }
        state.wait_for_db_swap().await;
    }
    ipc_task.abort();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("failed to install Ctrl+C handler: {e}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                error!("failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
