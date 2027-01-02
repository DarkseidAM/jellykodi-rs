# AGENTS.md — jellykodi-rs

Hybrid Jellyfin 12 client for CoreELEC: Rust sidecar daemon (`jellykodi-rs`)
+ thin Python Kodi shim (`plugin.video.jellykodi`). This file covers the
testing/CI machinery; see `README.md` for install/architecture and
`e2e/README.md` for the full harness guide.

## E2E harness layout

```text
e2e/
  conftest.py            # fixtures: fake_jellyfin, kodi_home, sidecar, ipc, recorder, run_plugin
  harness/               # headless Kodi world (addon loader + ServiceRunner, sidecar runner,
                         #   IPC client, temp Kodi home, MyVideos150.db helpers, xbmc stubs, recorder)
  fakejellyfin/          # aiohttp fake Jellyfin 12 + fault injection + /__admin control plane
  fixtures/              # fabricated library + committed shape snapshots (shapes/ = strings only)
  tests/                 # Tier 0 host suite (143 tests)
  parity/                # capture_shapes.py (live) + test_parity.py (offline vs committed shapes)
  kodi_container/        # Dockerfile, run.sh, drive.py — real-Kodi-in-Docker JSON-RPC tier
  box/                   # isolated.py — isolated temp-process CoreELEC box tier
```

## Run commands

```bash
scripts/e2e.sh tier0    # cargo build + pytest e2e/tests (host black-box suite)
scripts/e2e.sh parity   # pytest e2e/parity (shape-only fake-vs-real parity)
scripts/e2e.sh kodi     # e2e/kodi_container/run.sh (real Kodi in Docker, fake Jellyfin on host)
scripts/e2e.sh box      # e2e/box/isolated.py (temp daemon on CoreELEC; fake Kodi/Jellyfin; no live Kodi/TV)
scripts/e2e.sh all      # tier0 + parity
```

Unit gate (run all of these before claiming done):

```bash
cargo test
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
python3 -m py_compile plugin.video.jellykodi/default.py plugin.video.jellykodi/service.py \
  plugin.video.jellykodi/context.py plugin.video.jellykodi/version_match.py \
  plugin.video.jellykodi/addon_config.py plugin.video.jellykodi/setup_wizard.py
python3 tests/test_version_match.py
python3 tests/test_kodi_playback.py
python3 tests/test_setup_wizard.py
python3 tests/test_release_scripts.py
python3 tests/test_library_upgrade_notify.py
python3 -m pytest e2e/tests -q
python3 -m pytest e2e/parity -q
```

## CI policy and jobs matrix

Two workflows: `.github/workflows/e2e.yml` (the suite) and `release.yml`
(packaging + `release-please`; calls `e2e.yml` on `v*` tags or merged Release PRs and gates on its `gate` job).

| Job | MR / push to main | `v*` tag / Release PR merge | Notes |
| --- | --- | --- | --- |
| `rust` | ✅ blocking | ✅ blocking | `cargo test`, `cargo test --all-features`, clippy `-D warnings`, `cargo build` — on `ubuntu-latest` (x86_64) **and** `ubuntu-24.04-arm` (aarch64). |
| `python` | ✅ blocking | ✅ blocking | `py_compile` of the six shim files + `tests/test_version_match.py` + `tests/test_kodi_playback.py` + `tests/test_setup_wizard.py` + `tests/test_release_scripts.py`. |
| `host` | ✅ blocking (both arches) | ✅ blocking | `cargo build` + `pytest e2e/tests -q`; on failure, failing tests' `daemon.log` (plus any `*.log` shim/service log in the temp profile) is stashed into `e2e-artifacts/` and uploaded. |
| `parity-offline` | ✅ blocking | ✅ blocking | `pytest e2e/parity -q` against committed shapes — no secrets. |
| `kodi-container` | ✅ runs, non-blocking | ✅ blocking | `continue-on-error` only outside tags / `strict_kodi`; the `gate` job reads the step's real outcome and downgrades it to a warning on MRs. |
| `live-parity` | ❌ skipped | ✅ blocking | Re-captures shapes from the real server (`JF_*` secrets) into `E2E_SHAPES_DIR` and re-runs the parity suite. Also on the weekly schedule / manual dispatch (manual dispatch only from `main`, job behind the `live-parity` environment). Bounded by a 10-minute job timeout. |
| `box` | ❌ skipped | ✅ blocking | Isolated temp-process check on the CoreELEC box (`fake Jellyfin` via SSH reverse tunnel + `xbmc*` fake Kodi APIs; the candidate sandbox cannot access the live addon, profile, DBs, socket, Kodi service, or TV; the runner takes read-only pre/post snapshots of live Kodi state/PID, addon checksum, and DB stat metadata, requiring read access and failing if the addon binary or all DB metadata is missing). Final qualification stage: runs only after every other tier passes. Also on manual dispatch with `run_box` from `main` only. |
| `gate` | ✅ | ✅ | `if: always()`; enforces all of the above. On `v*` tags and `release-please` merges `release.yml`'s build/package/publish is `needs: [release-please, e2e]` on this gate — no green gate, no release. |

Policy invariants: `live-parity` sets `timeout-minutes` (10) and `box` sets
`timeout-minutes` (20) — both are read-only and bounded. No tag-triggered or
`strict_kodi` release job sets `continue-on-error`. Release gating is scoped to
releases: `release-please` opens Release PRs on `main` (`release-please-config.json`,
`.release-please-manifest.json`), creates tags + **draft** releases on merge, and
`release.yml` waits on `e2e` (`strict_kodi: true`) before injecting `<news>`,
publishing the draft release, and deploying GitHub Pages (`release.yml` uses `queue: max` concurrency, a live Pages feed version guard in `scripts/release_guards.py`, and draft-for-SHA rerun recovery); normal pushes to `main`
(and PRs) build `-dev` packages ungated (`test-and-build` whitelists a `skipped`
e2e result) while the e2e suite runs in its own workflow.

## Config knobs (optional `config.json` fields, `src/config.rs`)

All `#[serde(default)]` — legacy configs parse unchanged.

| Field | Default | Purpose |
| --- | --- | --- |
| `widget_now_timeout_secs` | `25` | Interactive widget refresh (`REFRESH_WIDGETS`) timeout. |
| `widget_prime_timeout_secs` | `80` | Startup widget prime (`PRIME_WIDGETS`) timeout. |
| `ws_reconnect_initial_ms` | `1000` | Initial WebSocket reconnect backoff (1..3600000 ms). |
| `ws_reconnect_max_ms` | `60000` | Max WebSocket reconnect backoff (1..3600000 ms). |
| `reauth_initial_backoff_ms` | `2000` | Initial failed re-auth retry delay (1..3600000 ms). |
| `reauth_max_backoff_ms` | `300000` | Max re-auth retry delay (`initial <= max <= 3600000` ms). |
| `server_id` | `None` | Optional Jellyfin public server ID written by the setup wizard; lets a token cache survive an address/IP change for the same server and identifies the map DB library owner. |
| `username` | `None` | Jellyfin username for reactive `AuthenticateByName` re-auth (must be set with `app_password`; never persisted for private-LAN HTTP by the wizard). |
| `app_password` | `None` | JellyfinSecurity app password for reactive `AuthenticateByName` re-auth. |
| `token_cache_path` | `<config dir>/token_cache.json` | Persisted refreshed token (`0600`, used when mtime >= `config.json` mtime; deleted by shim on Apply Settings). |
| `kodisync_publish_delay_secs` | `5` | KodiSyncQueue publish delay subtracted from delta checkpoints (0..3600 s; E2E sets `0` for deterministic delta tests). |
| `ipc_allow_other_uid` | `false` | Allow other UIDs to connect to the IPC Unix socket (mode `0666` instead of `0600` + `peer_cred` UID check; enabled by `e2e/box/isolated.py` for the cross-UID bridge). |

Auth behavior: on `401`/`403`, `JellyfinClient` and `ws` perform single-flight reactive re-auth via `POST /Users/AuthenticateByName` (pinned to `device_id`) and retry once; on failure, the daemon stays up, backs off, and reports `auth` state in `STATUS`.

Setup helper: `jellykodi-rs setup ...` runs without a config and is driven by the Kodi wizard (`setup_wizard.py`): `discover` (UDP 7359), `probe`, `users`, `login` (credentials on stdin), `quick-connect` (POST `/QuickConnect/Initiate`, poll `/QuickConnect/Connect`, exchange `/Users/AuthenticateWithQuickConnect`; secret stays in-process and is never printed), and `library` (read map identity). Private-LAN HTTP requires `--allow-private-http` and never stores the password. Map DB meta stores `server_id`/`user_id`/`server_url`: same identity + new URL rewrites `art.url` in place; changed identity runs a staged full resync with shrink protection bypassed, leaving existing data intact until the swap succeeds. The fake `/__admin/quickconnect` endpoint controls auto-authorization for e2e tests.

Plugin shim navigation: launching the add-on with no route (or `mode=root` / `mode=menu`) opens the root menu, listing supported Jellyfin library views (`LIBRARIES` → `/Users/{uid}/Views`, filtered to movies/tvshows/boxsets/mixed), All Collections, Favorites (All/Movies/Shows/Collections), Recently Added, Continue Watching, Next Up, and Search. Library discovery failures keep the static entries and add a retry entry plus a fixed-category warning log (never raw daemon/server error text). Paged browse uses `BROWSE collections <start> <limit>`, `BROWSE favorites all|movies|shows|collections <start> <limit>`, and `BROWSE library <view-id> <kind|-> <start> <limit>` (default limit 100, max 200; pages fetch `limit + 1` probes and append a “Next page” folder only when more results exist; first pages validate the view id/type through `/Views`, and the next URL carries the canonical library kind so later pages skip the lookup). Legacy `BROWSE <id>` expands BoxSet/Series/Season children unchanged; root entries for recent/continue/next-up reuse `WIDGET` and search reuses `SEARCH`.

Harness env knobs (names/purposes only, never values): `BOX_SSH_HOST`,
`BOX_SSH_USER` (must be root; default root), `JELLYKODI_E2E_KODI_PORT` (default 8080), `E2E_SHAPES_DIR`,
`E2E_VERBOSE`, `JF_URL`, `JF_TOKEN`, `JF_USER_ID`, `E2E_SEGMENT_SCAN_LIMIT`
— full table in `e2e/README.md`.

## `test-util` feature

`tests/ipc_commands.rs` (in-process `ipc::dispatch` integration tests) compiles
only under `--features test-util` (guarded by `#![cfg(feature = "test-util")]`),
so plain `cargo test` stays green and `cargo test --all-features` is what
actually runs those tests. **Always run both.** The feature is off in release
builds; the `jellykodi_rs` lib target exists to support these tests.

## Required GitHub secrets (names only)

`TS_OAUTH_CLIENT_ID` + `TS_OAUTH_SECRET` (a Tailscale OAuth client with the
`auth_keys` write scope and tag `tag:ci`; unlike a 90-day auth key its secret
does not expire — each run mints a short-lived node key), `BOX_SSH_KEY`, `BOX_SSH_HOST`,
`BOX_SSH_HOST_KEY` (a known_hosts line for the box; the job installs it before
SSH and fails if it is missing), `JF_URL`, `JF_TOKEN`, `JF_USER_ID` (live
parity capture). These are **repository-level** secrets: the box job no longer
references the retired `e2e-box` environment (verified: that environment has
no environment secrets or protection rules), so do not move required values to
environment-only secrets. The retired live box tier no longer uses
`KODI_RPC_USER` / `KODI_RPC_PASS`; keep or delete those repo secrets
independently. Never commit their values.

## Box-tier procedure (isolated remote daemon)

`e2e/box/isolated.py` is a non-mutating check of the candidate aarch64 binary
on the CoreELEC box. It SSHes in, creates a fresh root-owned `/tmp/jellykodi-e2e-*`
dir (`mktemp -d`, mode 0700) while holding the global box-run lock plus an
exclusive `flock` on that dir during setup, with a `nobody`-owned `run/`
subtree (mode `0711` so the bridge can traverse to the socket) and a
`systemd-network`-owned `bridge/` subtree (`0700`), copies the binary plus a
generated temp `config.json` + empty `MyVideos150.db` into `run/`, and starts
the binary as a sandboxed transient systemd unit as uid/gid 65534 (`nobody`)
with
`ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes`, `PrivateTmp=yes`,
`InaccessiblePaths=/storage/.kodi /storage/backup`,
`BindPaths=<host-temp>/run:/tmp/run`, `RuntimeMaxSec=300`, and
`ExecStopPost=+/bin/rm -rf <host-temp>/run`. The private `/tmp` plus per-run
bind means concurrent runs cannot see or alter each other's fixtures. Every
daemon path lives inside `/tmp/run` (socket, `kodi_db_dir`, `staging_dir`, map
DB, log). During setup a persistent SSH holder holds the global
`/run/jellykodi-e2e-global.lock` (root:systemd-network, mode 0660) plus an
exclusive `flock` on the staging dir. Before starting the bridge the holder is
released; the bridge unit atomically acquires the global lock itself
(nonblocking with a brief retry) and holds it for its lifetime, failing if
another run owns it. The daemon unit has `After`/`BindsTo`/`Requisite` on the
bridge unit, so it cannot start without the bridge and stops if the bridge
stops. Admissions fail `BUSY` if the global lock is held or if any existing
staging dir's daemon or bridge unit is still active or its status is
unavailable. A second
sandboxed unprivileged transient unit (`<unit>-bridge`) runs under the distinct
`systemd-network` identity (uid/gid 193, not the candidate's 65534) and listens
on `bridge/bridge.sock` (mode 0600 inside the `systemd-network`-owned `bridge/`
dir under the root-only temp tree the candidate cannot reach), forwarding to
the daemon's `0666` socket at `/tmp/run/jellykodi.sock` (opted in via
`"ipc_allow_other_uid": true`; default is `0600` + `peer_cred` UID check); the runner's SSH local
forward targets only that bridge socket. The distinct bridge UID (plus
`InaccessiblePaths`) means the candidate cannot replace the SSH-facing endpoint
via `/proc/<bridge-pid>/root` or follow a candidate-controlled socket symlink
into live Kodi. Fake Jellyfin runs on the runner with the unauthenticated
`/__admin` control plane disabled (`enable_admin=False`) and is exposed to the
box via an SSH reverse tunnel bound to box loopback; the single-run global lock
prevents overlapping runs from sharing loopback fake listeners. The real shim
runs on the runner against `e2e.harness.kodi_stubs` (fake `xbmc*` APIs) over
the forwarded bridge socket.
Artifact reads (`daemon.log`) run inside the same nobody sandbox via
`systemd-run --pipe`, and the temp DB is captured as one SQLite-consistent
backup (`sqlite3.Connection.backup`) inside that sandbox before the runner
evaluates counts, so candidate-created symlinks cannot reach live or root-only
files and DB/WAL writes cannot produce a mixed snapshot. Old staging dirs
(>15 min) are reclaimed only after taking the directory flock (setup holds it;
active units are skipped by the unit-state checks) and confirming complete,
recognized `ActiveState`/`LoadState`
values for both the daemon and bridge units are non-active/not-loaded; status
queries fail closed. SIGTERM and SIGINT are deferred during cleanup so both
units stop and both temp subtrees are removed, with each unit stop attempted
independently. If SSH fails during cleanup, the stop attempts can fail and the
remote directory may remain; the run reports the cleanup failure, the units
self-expire via `RuntimeMaxSec`, and a later run may reclaim the old directory
only after the documented flock/status checks pass.
The candidate sandbox cannot read or write any live Kodi/profile/DB/socket/addon
path. The runner takes read-only pre/post snapshots of live Kodi service
state/PID, the live addon binary checksum, and live DB stat metadata — those
live paths must be readable, and the run fails if the addon binary or all live
DB stat evidence is missing. No live path is modified, no `systemctl` Kodi
stop/start, no `killall`, no `KODI_RPC_*` credentials, and no TV playback.

Assertions: `STATUS` online, full sync completes into the temp DB (fabricated
movie/series/season/episode/set fixture rows verified after fetching the temp DB
back), shim widget render and `PLAY` resolution (including the exact resolved
stream URL) succeed, daemon log read is checked and has no `ERROR` lines (ANSI
stripped), cleanup normally stops only the recorded transient units and removes
only the temp dir (reporting failure and leaving the remote dir if SSH fails),
and validated read-only snapshots prove live Kodi service PID/state + live addon
binary checksum did not change (live DB stat changes are reported as possible
user/Kodi activity, not failure). A failed run needs no rollback because the
live installation was never modified.

The job serializes on the `e2e-box` concurrency group; tag runs execute it
automatically as the final qualification stage (after every other tier passes),
and manual `run_box` dispatch is `main` only. The old live-deploy
`deploy.sh`/`rollback.sh`/`smoke.py` flow is retired; manual release deployment
to the box remains an explicit operator action outside CI. No GitHub
`environment:` is referenced by the box job (the previous auto-created
`e2e-box` environment should be deleted in repo Settings → Environments).

## Library format versioning

Bump `LIBRARY_FORMAT_VERSION` in `src/sync/schema.rs` whenever a change alters
rows, columns, tags, artwork, or mappings written to `MyVideos*.db` or
`jellykodi_map.db`. When the persisted `library_format_version` in the map DB is
older (or missing), the daemon automatically triggers a non-destructive
background full refresh that keeps the existing library usable until the staged
rebuild swaps in atomically. Downgrades (stored version higher than the running
binary) and corrupt/unparseable version values are skipped safely without
forcing a rebuild or overwriting the stored stamp. Upgrade attempts are capped
at 3 hard failures per process; transient failures retry with backoff without
consuming or resetting the cap before stopping automatic retries. The outcome is
surfaced via `STATUS` (`library_upgrade_gen` / `library_upgrade_notice`) and
shown as a Kodi notification by the shim.

## Hard rule: no real data in git

No real library data, tokens, user ids, item ids, titles, or media file paths
may ever be committed. Parity shapes are `"<json.path>:<type>"` strings with
dynamic keys collapsed to `<key>`, guarded by layered leak checks (capture
aborts on hits; the parity suite self-tests the guard). Keep fixtures
fabricated.
